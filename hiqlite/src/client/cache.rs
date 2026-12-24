use crate::client::helpers::await_channel_response;
use crate::client::stream::{ClientCachePayload, ClientStreamReq};
use crate::helpers::{deserialize_serde, serialize_serde};
use crate::network::api::ApiStreamResponsePayload;
use crate::store::state_machine::memory::kv_handler::CacheRequestHandler;
use crate::store::state_machine::memory::state_machine::{CacheRequest, CacheResponse};
use crate::{CacheVariants, Client, Error};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::sync::oneshot;

impl Client {
    /// Clears a single cache.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    pub async fn clear_cache<C>(&self, cache: C) -> Result<(), Error>
    where
        C: CacheVariants,
    {
        self.rate_limit_cache().await?;

        self.cache_req_retry(
            CacheRequest::Clear {
                cache: cache.hiqlite_cache_name().to_string(),
            },
            false,
        )
        .await?;

        Ok(())
    }

    /// Clears all counters for the given Cache
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    #[cfg(feature = "counters")]
    pub async fn clear_counters<C>(&self, cache: C) -> Result<(), Error>
    where
        C: CacheVariants,
    {
        self.rate_limit_cache().await?;

        self.cache_req_retry(
            CacheRequest::ClearCounters {
                cache: cache.hiqlite_cache_name().to_string(),
            },
            false,
        )
        .await?;

        Ok(())
    }

    /// Clears all available caches.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    pub async fn clear_cache_all(&self) -> Result<(), Error> {
        self.rate_limit_cache().await?;

        self.cache_req_retry(CacheRequest::ClearAll, false).await?;
        Ok(())
    }

    /// GET a value from the cache.
    ///
    /// ```rust, ignore
    /// let key = "my key 1";
    /// let value = Value {
    ///     id: "some id".to_string(),
    ///     num: 1337,
    ///     description: Some("My Example Description".to_string()),
    /// };
    ///
    /// // Insert a value that will expire 1 second later. Each value has its own custom expiry.
    /// client.put(Cache::One, key, &value, Some(1)).await?;
    ///
    /// let v: Value = client.get(Cache::One, key).await?.unwrap();
    //  assert_eq!(v, value);
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Bincode`] when the stored value cannot be deserialized into `V`. Everything
    /// [`Self::get_bytes`] can return is passed through unchanged.
    pub async fn get<C, K, V>(&self, cache: C, key: K) -> Result<Option<V>, Error>
    where
        C: CacheVariants,
        K: Into<String>,
        V: for<'a> Deserialize<'a>,
    {
        match self.get_bytes(cache, key).await {
            Ok(value) => {
                if let Some(v) = value {
                    Ok(Some(deserialize_serde(&v)?))
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// GET a raw bytes value from the cache.
    ///
    /// Works in the same way as `.get()` without any value mapping.
    ///
    /// # Errors
    ///
    /// [`Error::Error`] when the answer channel of the cache handler is closed,
    /// [`Error::Connect`] when it times out, and on a node that is not the leader the answer of
    /// the remote read, with exactly one re-send after [`Error::LeaderChange`].
    ///
    /// # Panics
    ///
    /// If the cache handler for the requested cache index is not running.
    pub async fn get_bytes<C, K>(&self, cache: C, key: K) -> Result<Option<Vec<u8>>, Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        if let Some(state) = &self.inner.state {
            let (ack, rx) = oneshot::channel();
            state
                .raft_cache
                .tx_caches
                .get(cache.hiqlite_cache_name())
                .unwrap()
                .send(CacheRequestHandler::Get {
                    key: key.into(),
                    reply: ack,
                })
                .expect("cache handler to always be running");
            let value = await_channel_response(rx).await?;
            Ok(value)
        } else {
            let res = self
                .cache_req_retry(
                    CacheRequest::Get {
                        cache: cache.hiqlite_cache_name().into(),
                        key: key.into(),
                    },
                    true,
                )
                .await?;
            match res {
                CacheResponse::Value(opt) => Ok(opt),
                _ => unreachable!(),
            }
        }
    }

    /// GET a full snapshot of the current cache.
    ///
    /// This function does not for remote caches, only if this node is actually a Raft member.
    ///
    /// CAUTION: Entry expiry does not work on a snapshot. This is frozen in time and not live data!
    ///
    /// # Errors
    ///
    /// [`Error::Error`] when this node is not a Raft member - a snapshot only exists on a
    /// member. [`Error::Error`] and [`Error::Connect`] when the local cache handler does not
    /// answer, and [`Error::Bincode`] for a value that cannot be deserialized into `V`.
    ///
    /// # Panics
    ///
    /// If the cache handler for the requested cache index is not running.
    pub async fn get_snapshot<C, V>(&self, cache: C) -> Result<BTreeMap<String, V>, Error>
    where
        C: CacheVariants,
        V: for<'a> Deserialize<'a>,
    {
        if let Some(state) = &self.inner.state {
            let (ack, rx) = oneshot::channel();
            state
                .raft_cache
                .tx_caches
                .get(cache.hiqlite_cache_name())
                .unwrap()
                .send(CacheRequestHandler::SnapshotBuildCacheOnly { reply: ack })
                .expect("cache handler to always be running");
            let snapshot = await_channel_response(rx).await?;

            let mut res = BTreeMap::new();
            for (k, v) in snapshot {
                res.insert(k, deserialize_serde(&v)?);
            }
            Ok(res)
        } else {
            Err(Error::Error(
                "This function does only work for Raft members and not on remote nodes.".into(),
            ))
        }
    }

    /// Returns the number of values currently stored in the given cache.
    ///
    /// This function does not work for remote caches, only if this node is actually a Raft member.
    ///
    /// # Errors
    ///
    /// [`Error::Error`] when this node is not a Raft member - only a member holds the cache
    /// values locally. [`Error::Error`] and [`Error::Connect`] when the local cache handler does
    /// not answer.
    ///
    /// # Panics
    ///
    /// If the cache handler for the requested cache index is not running.
    pub async fn cache_len<C>(&self, cache: C) -> Result<usize, Error>
    where
        C: CacheVariants,
    {
        if let Some(state) = &self.inner.state {
            let (ack, rx) = oneshot::channel();
            state
                .raft_cache
                .tx_caches
                .get(cache.hiqlite_cache_name())
                .unwrap()
                .send(CacheRequestHandler::Len { reply: ack })
                .expect("cache handler to always be running");
            await_channel_response(rx).await
        } else {
            Err(Error::Error(
                "This function does only work for Raft members and not on remote nodes.".into(),
            ))
        }
    }

    /// `Put` a value into the cache.
    /// The optional `ttl` is the lifetime of the value in seconds from *now* on.
    ///
    /// ```rust, ignore
    /// let key = "my key 1";
    /// let value = Value {
    ///     id: "some id".to_string(),
    ///     num: 1337,
    ///     description: Some("My Example Description".to_string()),
    /// };
    ///
    /// // Insert a value that will expire 1 second later. Each value has its own custom expiry.
    /// client.put(Cache::One, key, &value, Some(1)).await?;
    ///
    /// let v: Value = client.get(Cache::One, key).await?.unwrap();
    ///  assert_eq!(v, value);
    /// ```
    ///
    /// # Errors
    ///
    /// Everything [`Self::put_bytes`] returns is passed through unchanged.
    ///
    /// # Panics
    ///
    /// If the given value cannot be serialized with serde.
    pub async fn put<C, K, V>(
        &self,
        cache: C,
        key: K,
        value: &V,
        ttl: Option<i64>,
    ) -> Result<(), Error>
    where
        C: CacheVariants,
        K: Into<String>,
        V: Serialize,
    {
        // `put_bytes` below applies the cache rate limit itself
        self.put_bytes(cache, key, serialize_serde(value), ttl)
            .await?;
        Ok(())
    }

    /// PUT a raw bytes value into the cache
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    pub async fn put_bytes<C, K>(
        &self,
        cache: C,
        key: K,
        value: Vec<u8>,
        ttl: Option<i64>,
    ) -> Result<(), Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        self.rate_limit_cache().await?;

        self.cache_req_retry(
            CacheRequest::Put {
                cache: cache.hiqlite_cache_name().to_string(),
                key: key.into(),
                value,
                expires: ttl.map(|seconds| {
                    Timestamp::now()
                        .as_microsecond()
                        .saturating_add(seconds.saturating_mul(1_000_000))
                }),
            },
            false,
        )
        .await?;

        Ok(())
    }

    /// `Delete` a value from the cache.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    pub async fn delete<C, K>(&self, cache: C, key: K) -> Result<(), Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        self.rate_limit_cache().await?;

        self.cache_req_retry(
            CacheRequest::Delete {
                cache: cache.hiqlite_cache_name().to_string(),
                key: key.into(),
            },
            false,
        )
        .await?;

        Ok(())
    }

    /// GET and REMOVE a value from the cache in one atomic step.
    ///
    /// Of several concurrent `get_remove` calls for the same key, exactly one
    /// returns the value; all others get `None`.
    ///
    /// # Errors
    ///
    /// [`Error::Bincode`] when the stored value cannot be deserialized into `V`. Everything
    /// [`Self::get_remove_bytes`] returns is passed through unchanged.
    pub async fn get_remove<C, K, V>(&self, cache: C, key: K) -> Result<Option<V>, Error>
    where
        C: CacheVariants,
        K: Into<String>,
        V: for<'a> Deserialize<'a>,
    {
        // `get_remove_bytes` below applies the cache rate limit itself
        match self.get_remove_bytes(cache, key).await {
            Ok(value) => {
                if let Some(v) = value {
                    Ok(Some(deserialize_serde(&v)?))
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// GET and REMOVE a raw bytes value from the cache in one atomic step.
    ///
    /// Works in the same way as `.get_remove()` without any value mapping.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    pub async fn get_remove_bytes<C, K>(&self, cache: C, key: K) -> Result<Option<Vec<u8>>, Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        self.rate_limit_cache().await?;

        let res = self
            .cache_req_retry(
                CacheRequest::GetRemove {
                    cache: cache.hiqlite_cache_name().to_string(),
                    key: key.into(),
                },
                false,
            )
            .await?;
        match res {
            CacheResponse::Value(opt) => Ok(opt),
            _ => unreachable!(),
        }
    }

    /// REPLACE a value in the cache and return the previous value (if the key existed).
    /// The optional `ttl` is the lifetime of the value in seconds from *now* on.
    ///
    /// # Errors
    ///
    /// [`Error::Bincode`] when the previous value cannot be deserialized into `V`. Everything
    /// [`Self::replace_bytes`] returns is passed through unchanged.
    ///
    /// # Panics
    ///
    /// If the given value cannot be serialized with serde.
    pub async fn replace<C, K, V>(
        &self,
        cache: C,
        key: K,
        value: &V,
        ttl: Option<i64>,
    ) -> Result<Option<V>, Error>
    where
        C: CacheVariants,
        K: Into<String>,
        V: Serialize + for<'a> Deserialize<'a>,
    {
        // `replace_bytes` below applies the cache rate limit itself
        match self
            .replace_bytes(cache, key, serialize_serde(value), ttl)
            .await
        {
            Ok(value) => {
                if let Some(v) = value {
                    Ok(Some(deserialize_serde(&v)?))
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// REPLACE a raw bytes value in the cache and return the previous value.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    pub async fn replace_bytes<C, K>(
        &self,
        cache: C,
        key: K,
        value: Vec<u8>,
        ttl: Option<i64>,
    ) -> Result<Option<Vec<u8>>, Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        self.rate_limit_cache().await?;

        let res = self
            .cache_req_retry(
                CacheRequest::Replace {
                    cache: cache.hiqlite_cache_name().to_string(),
                    key: key.into(),
                    value,
                    expires: ttl.map(|seconds| {
                        Timestamp::now()
                            .as_microsecond()
                            .saturating_add(seconds.saturating_mul(1_000_000))
                    }),
                },
                false,
            )
            .await?;
        match res {
            CacheResponse::Value(opt) => Ok(opt),
            _ => unreachable!(),
        }
    }

    /// Get the current counter value for the Cache + Key
    ///
    /// # Errors
    ///
    /// [`Error::Error`] when the answer channel of the cache handler is closed,
    /// [`Error::Connect`] when it times out, and on a node that is not the leader the answer of
    /// the remote read, with exactly one re-send after [`Error::LeaderChange`].
    ///
    /// # Panics
    ///
    /// If the cache handler for the requested cache index is not running.
    #[cfg(feature = "counters")]
    pub async fn counter_get<C, K>(&self, cache: C, key: K) -> Result<Option<i64>, Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        if let Some(state) = &self.inner.state {
            let (ack, rx) = oneshot::channel();
            state
                .raft_cache
                .tx_caches
                .get(cache.hiqlite_cache_name())
                .unwrap()
                .send(CacheRequestHandler::CounterGet {
                    key: key.into(),
                    reply: ack,
                })
                .expect("cache handler to always be running");
            let value = await_channel_response(rx).await?;
            Ok(value)
        } else {
            let res = self
                .cache_req_retry(
                    CacheRequest::CounterGet {
                        cache: cache.hiqlite_cache_name().into(),
                        key: key.into(),
                    },
                    true,
                )
                .await?;
            match res {
                CacheResponse::CounterValue(opt) => Ok(opt),
                _ => unreachable!(),
            }
        }
    }

    /// Sets the counter to a fixed value, no matter what the current one is.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    #[cfg(feature = "counters")]
    pub async fn counter_set<C, K>(&self, cache: C, key: K, value: i64) -> Result<(), Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        self.rate_limit_cache().await?;

        self.cache_req_retry(
            CacheRequest::CounterSet {
                cache: cache.hiqlite_cache_name().to_string(),
                key: key.into(),
                value,
            },
            false,
        )
        .await?;

        Ok(())
    }

    /// Adds the given value to the Cache + Key and returns the new value.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    ///
    /// # Panics
    ///
    /// If the cache answers the counter add with anything but a counter value.
    #[cfg(feature = "counters")]
    pub async fn counter_add<C, K>(&self, cache: C, key: K, value: i64) -> Result<i64, Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        self.rate_limit_cache().await?;

        let resp = self
            .cache_req_retry(
                CacheRequest::CounterAdd {
                    cache: cache.hiqlite_cache_name().to_string(),
                    key: key.into(),
                    value,
                },
                false,
            )
            .await?;
        match resp {
            CacheResponse::CounterValue(v) => {
                Ok(v.expect("to always get a CounterValue after CounterAdd"))
            }
            _ => unreachable!(),
        }
    }

    /// Deletes the counter for the given Cache + Key and frees up the memory, while setting it to
    /// `0` would keep it in memory.
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the cache rate limit is exhausted. Otherwise the answer of the
    /// cache write: a Raft write error like [`Error::ClientWriteErrorCache`], [`Error::Error`]
    /// when the request cannot be handed to the leader's stream, [`Error::Connect`] when its
    /// answer times out, and exactly one re-send after [`Error::LeaderChange`].
    #[cfg(feature = "counters")]
    pub async fn counter_del<C, K>(&self, cache: C, key: K) -> Result<(), Error>
    where
        C: CacheVariants,
        K: Into<String>,
    {
        self.rate_limit_cache().await?;

        self.cache_req_retry(
            CacheRequest::CounterDel {
                cache: cache.hiqlite_cache_name().to_string(),
                key: key.into(),
            },
            false,
        )
        .await?;

        Ok(())
    }

    /// Returns the number of counters currently stored in the given cache.
    ///
    /// This function does not work for remote caches, only if this node is actually a Raft member.
    ///
    /// # Errors
    ///
    /// [`Error::Error`] when this node is not a Raft member - only a member holds the counters
    /// locally. [`Error::Error`] and [`Error::Connect`] when the local cache handler does not
    /// answer.
    ///
    /// # Panics
    ///
    /// If the cache handler for the requested cache index is not running.
    #[cfg(feature = "counters")]
    pub async fn counters_len<C>(&self, cache: C) -> Result<usize, Error>
    where
        C: CacheVariants,
    {
        if let Some(state) = &self.inner.state {
            let (ack, rx) = oneshot::channel();
            state
                .raft_cache
                .tx_caches
                .get(cache.hiqlite_cache_name())
                .unwrap()
                .send(CacheRequestHandler::CountersLen { reply: ack })
                .expect("cache handler to always be running");
            await_channel_response(rx).await
        } else {
            Err(Error::Error(
                "This function does only work for Raft members and not on remote nodes.".into(),
            ))
        }
    }

    pub(crate) async fn cache_req_retry(
        &self,
        cache_req: CacheRequest,
        is_remote_get: bool,
    ) -> Result<CacheResponse, Error> {
        match self.cache_req(cache_req.clone(), is_remote_get).await {
            Ok(resp) => Ok(resp),
            Err(err) => {
                if self
                    .was_leader_update_error(
                        &err,
                        &self.inner.leader_cache,
                        &self.inner.leader_lookup_cache,
                        &self.inner.tx_client_cache,
                    )
                    .await
                {
                    self.cache_req(cache_req, is_remote_get).await
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn cache_req(
        &self,
        cache_req: CacheRequest,
        is_remote_get: bool,
    ) -> Result<CacheResponse, Error> {
        if let Some(state) = self.is_leader_cache_with_state() {
            let res = Self::client_write_local(&state.raft_cache.raft, cache_req).await?;
            Ok(res.data)
        } else {
            let (ack, rx) = oneshot::channel();
            let payload = if is_remote_get {
                ClientStreamReq::CacheGet(ClientCachePayload {
                    request_id: self.new_request_id(),
                    cache_req,
                    ack,
                })
            } else {
                ClientStreamReq::Cache(ClientCachePayload {
                    request_id: self.new_request_id(),
                    cache_req,
                    ack,
                })
            };

            self.inner
                .tx_client_cache
                .send_async(payload)
                .await
                .map_err(|err| Error::Error(err.to_string().into()))?;
            let res = await_channel_response(rx).await??;
            match res {
                ApiStreamResponsePayload::Cache(res) => res,
                #[cfg(any(feature = "sqlite", feature = "dlock", feature = "listen_notify"))]
                _ => unreachable!(),
            }
        }
    }
}
