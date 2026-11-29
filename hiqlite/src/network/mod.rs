use crate::Error;
use crate::app_state::AppState;
use crate::helpers::{deserialize, serialize};
use axum::http::header::{ACCEPT, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::{Json, body};
use bincode_next::{Decode, Encode};
use constant_time_eq::constant_time_eq;
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::sync::Arc;

pub use raft_client::NetworkStreaming;

pub(crate) mod api;
mod challenge_response;
pub(crate) mod handshake;
pub(crate) mod management;
pub(crate) mod raft_client;
pub(crate) mod raft_server;
pub(crate) mod tcp_socket;
pub(crate) mod web_socket_connect;

pub(crate) type AppStateExt = axum::extract::State<Arc<AppState>>;
pub(crate) type WireMetrics = openraft::RaftMetrics<TypeConfigWire>;
pub(crate) type WireMembership = openraft::type_config::alias::StoredMembershipOf<TypeConfigWire>;
pub(crate) type WireVote = openraft::type_config::alias::VoteOf<TypeConfigWire>;
pub(crate) type WireSnapshotMeta = openraft::type_config::alias::SnapshotMetaOf<TypeConfigWire>;

// The socket shape of the types openraft carries in its messages. openraft 0.10 made their fields
// public, so these are our own types and the seam to openraft is a conversion, which lets the socket
// use the derived encoder and not the serde adapter.

/// The stall `__mimic_network_latency` puts between two batches of frames on a Raft socket.
/// 50 µs per direction sits between a fast 1G and a 10G LAN.
#[cfg(feature = "__mimic_network_latency")]
const MIMIC_NETWORK_LATENCY: std::time::Duration = std::time::Duration::from_micros(50);

/// The queue a Raft socket writer drains, used by the node that sends and by the node that
/// answers, so a run sees the stall in both directions of a request.
///
/// Without `__mimic_network_latency` this is the queue itself, one message after the other. With
/// it, the queue hands over a message, stalls for `MIMIC_NETWORK_LATENCY`, and collects whatever
/// piled up during that stall into a batch it hands over without any further stall. A sender that
/// keeps requests in flight pays the stall once for a whole batch, a sender that waits for every
/// answer pays it for each one.
pub(crate) struct WriteQueue<'q, M> {
    rx: &'q flume::Receiver<M>,
    /// A message this poll took out of the channel and has not handed out yet. The latency the
    /// mimic feature simulates is an await inside `next`, and a caller that polls `next` against a
    /// timer drops that poll, so the message lives here between polls and cannot be lost.
    #[cfg(feature = "__mimic_network_latency")]
    pending: Option<M>,
    #[cfg(feature = "__mimic_network_latency")]
    batch: std::collections::VecDeque<M>,
}

impl<M> WriteQueue<'_, M> {
    pub(crate) fn new(rx: &flume::Receiver<M>) -> WriteQueue<'_, M> {
        WriteQueue {
            rx,
            #[cfg(feature = "__mimic_network_latency")]
            pending: None,
            #[cfg(feature = "__mimic_network_latency")]
            batch: std::collections::VecDeque::new(),
        }
    }

    /// The next message to write, `None` once the queue is closed.
    ///
    /// Cancel safe: a poll that is dropped mid-way keeps its message in the queue, and the next
    /// poll hands it out.
    #[inline]
    pub(crate) async fn next(&mut self) -> Option<M> {
        #[cfg(feature = "__mimic_network_latency")]
        {
            if let Some(msg) = self.pending.take().or_else(|| self.batch.pop_front()) {
                return Some(msg);
            }
            let msg = self.rx.recv_async().await.ok()?;
            self.pending = Some(msg);
            tokio::time::sleep(MIMIC_NETWORK_LATENCY).await;
            while let Ok(msg) = self.rx.try_recv() {
                self.batch.push_back(msg);
            }
            self.pending.take()
        }
        #[cfg(not(feature = "__mimic_network_latency"))]
        {
            // `recv_async` gives the message back to the channel when a poll is cancelled.
            self.rx.recv_async().await.ok()
        }
    }
}

// openraft makes its membership, vote and snapshot types generic over the type config. The
// network layer serves both groups at runtime and pins them to this one config, because every
// type we carry over it is built from `NodeId`, `Node` and the macro defaults only - never from
// `D`/`R`. All our configs use the same values there, so the aliases below resolve to the exact
// same types as the groups' own and the seam is a pass, not a conversion. `RaftMetrics` is generic
// over the config itself, so it cannot be a single alias; shared code carries it as `WireMetrics`
// (the decode of a remote `/cluster/metrics` response) and the same argument applies to every type
// it is built from - which the guards below pin, one alias at a time.
openraft::declare_raft_types!(
    pub(crate) TypeConfigWire:
        D = String,
        R = String,
        Node = crate::Node,
);

// Guards the assumption the shared paths are built on: if a group ever changes its node id, node or
// membership type, these identity functions stop compiling instead of silently drifting.
#[cfg(feature = "sqlite")]
const _: fn(
    openraft::type_config::alias::VoteOf<crate::store::state_machine::sqlite::TypeConfigSqlite>,
) -> WireVote = |vote| vote;
#[cfg(feature = "sqlite")]
const _: fn(
    openraft::type_config::alias::SnapshotMetaOf<
        crate::store::state_machine::sqlite::TypeConfigSqlite,
    >,
) -> WireSnapshotMeta = |meta| meta;
#[cfg(feature = "sqlite")]
const _: fn(
    openraft::type_config::alias::StoredMembershipOf<
        crate::store::state_machine::sqlite::TypeConfigSqlite,
    >,
) -> WireMembership = |membership| membership;
#[cfg(feature = "cache")]
const _: fn(
    openraft::type_config::alias::VoteOf<crate::store::state_machine::memory::TypeConfigCache>,
) -> WireVote = |vote| vote;
#[cfg(feature = "cache")]
const _: fn(
    openraft::type_config::alias::SnapshotMetaOf<
        crate::store::state_machine::memory::TypeConfigCache,
    >,
) -> WireSnapshotMeta = |meta| meta;
#[cfg(feature = "cache")]
const _: fn(
    openraft::type_config::alias::StoredMembershipOf<
        crate::store::state_machine::memory::TypeConfigCache,
    >,
) -> WireMembership = |membership| membership;

// The same guard for the aliases `RaftMetrics` and the `Error` payloads are built from. They all
// resolve to the macro defaults today, so each of these is an identity - and it stops being one the
// moment a config sets `D`/`R`-derived `NodeId`, `LeaderId`, `Membership`, `LogId` or `Instant`.
macro_rules! wire_alias_guard {
    ($alias:ident) => {
        #[cfg(feature = "sqlite")]
        const _: fn(
            openraft::type_config::alias::$alias<
                crate::store::state_machine::sqlite::TypeConfigSqlite,
            >,
        ) -> openraft::type_config::alias::$alias<TypeConfigWire> = |x| x;
        #[cfg(feature = "cache")]
        const _: fn(
            openraft::type_config::alias::$alias<
                crate::store::state_machine::memory::TypeConfigCache,
            >,
        ) -> openraft::type_config::alias::$alias<TypeConfigWire> = |x| x;
    };
}

wire_alias_guard!(NodeIdOf);
wire_alias_guard!(CommittedLeaderIdOf);
wire_alias_guard!(MembershipOf);
wire_alias_guard!(LogIdOf);
wire_alias_guard!(SnapshotSignatureOf);
wire_alias_guard!(SerdeInstantOf);

// `RaftMetrics` and the openraft errors are generic over the config, so an identity function can't
// express the guard; size and alignment are what Rust can check here, and the test at the bottom of
// this module covers the layout itself.
#[cfg(feature = "sqlite")]
const _: () = assert!(
    size_of::<openraft::RaftMetrics<crate::store::state_machine::sqlite::TypeConfigSqlite>>()
        == size_of::<WireMetrics>()
);
#[cfg(feature = "sqlite")]
const _: () = assert!(
    align_of::<openraft::RaftMetrics<crate::store::state_machine::sqlite::TypeConfigSqlite>>()
        == align_of::<WireMetrics>()
);
#[cfg(feature = "cache")]
const _: () = assert!(
    size_of::<openraft::RaftMetrics<crate::store::state_machine::memory::TypeConfigCache>>()
        == size_of::<WireMetrics>()
);
#[cfg(feature = "cache")]
const _: () = assert!(
    align_of::<openraft::RaftMetrics<crate::store::state_machine::memory::TypeConfigCache>>()
        == align_of::<WireMetrics>()
);

/// Bytes of payload per message chunk on the Raft socket: the snapshot chunks, and the pieces of a
/// message that is too big to travel as one. The WebSocket reader refuses a message at 64 MiB, and a
/// message anywhere near that is a stall on both ends already, so nothing bigger than this leaves a
/// writer as a single frame.
pub(crate) const WIRE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// One chunk of a message that is too big for a single socket message.
#[derive(Debug, Encode, Decode)]
pub struct WireChunk {
    /// Groups the chunks of one message: the id of the request or response they rebuild.
    pub group: usize,
    /// Position of this chunk in the message, starting at zero.
    pub seq: u32,
    /// The end of the message. Only then is it handed on.
    pub last: bool,
    pub data: Vec<u8>,
}

/// What travels on the Raft socket in one message: a whole request towards a peer, a whole response
/// back, or one chunk of a message that is too big for a single frame. A receiver reassembles the
/// chunks and only then hands the message to openraft.
#[derive(Debug, Encode, Decode)]
pub enum WireEnvelope<T> {
    Message(T),
    Chunk(WireChunk),
}

/// Puts back together the messages a peer sent as `WireEnvelope::Chunk` pieces.
pub(crate) struct ChunkAssembler {
    parts: rustc_hash::FxHashMap<usize, Vec<u8>>,
}

impl ChunkAssembler {
    fn new() -> Self {
        Self {
            parts: rustc_hash::FxHashMap::default(),
        }
    }

    /// Add one chunk, and return the finished message when its last chunk arrives. The chunks of a
    /// message come from one writer over one socket, so they arrive in order.
    fn take(&mut self, chunk: &WireChunk) -> Option<Vec<u8>> {
        let entry = self.parts.entry(chunk.group).or_default();
        entry.extend_from_slice(&chunk.data);
        if chunk.last {
            self.parts.remove(&chunk.group)
        } else {
            None
        }
    }
}

/// The name of the header that carries a node's API secret.
///
/// The value is always a bearer token:
///
/// ```text
/// Authorization: Bearer <secret_api>
/// ```
///
/// The name is the standard `Authorization` on purpose: loggers, proxies and client libraries mark
/// it as sensitive by default, which a custom `X-API-SECRET` header never was. Requests that carry
/// anything else in it are rejected, see [`validate_bearer`].
pub const HEADER_NAME_SECRET: &str = "authorization";

/// The scheme in front of the API secret inside [`HEADER_NAME_SECRET`].
///
/// Every client sends the header with the `bearer_auth` method of its HTTP client, which produces
/// exactly `Bearer <secret_api>`.
pub const BEARER_SCHEME: &str = "Bearer ";

#[inline]
fn get_payload<T>(headers: &HeaderMap, body: &body::Bytes) -> Result<T, Error>
where
    T: for<'a> Deserialize<'a> + Decode<()>,
{
    if let Some(typ) = headers.get(CONTENT_TYPE)
        && typ == HeaderValue::from_static("application/json")
    {
        return Ok(serde_json::from_slice(body.as_ref())?);
    }
    Ok(deserialize(body.as_ref())?)
}

/// Answer a `/cluster` request in the format the client asked for with its `Accept` header.
/// # Errors
/// - [`Error::Bincode`] - if `payload` cannot be serialized on the native wire format
#[inline]
fn fmt_ok<S: Debug + Serialize + Encode>(
    headers: &HeaderMap,
    payload: S,
) -> Result<Response, Error> {
    if let Some(accept) = headers.get(ACCEPT)
        && accept == HeaderValue::from_static("application/json")
    {
        return Ok(Json(payload).into_response());
    }
    Ok(serialize_network(&payload)?.into_response())
}

/// Answer a `/cluster` request like `fmt_ok`, but on the serde wire format.
///
/// Two answers ride here, and both are openraft's own types: the metrics of a Raft group and the
/// membership of one. They have serde impls and nothing else that can encode them, and a client can
/// ask for JSON, which is what the serde derives on the public API types are for. The goldens in
/// the state machine pin these bytes as identical to what the derived codecs produce for the same
/// values.
/// # Errors
/// - [`Error::Bincode`] - if `payload` cannot be serialized on the serde wire format
#[inline]
fn fmt_ok_serde<S: Debug + Serialize>(headers: &HeaderMap, payload: S) -> Result<Response, Error> {
    if let Some(accept) = headers.get(ACCEPT)
        && accept == HeaderValue::from_static("application/json")
    {
        return Ok(Json(payload).into_response());
    }
    // Not `serialize_serde`: a request answer is a response a client waits for, so a broken payload
    // is answered with an error there instead of panicking.
    Ok(
        bincode_next::serde::encode_to_vec(&payload, bincode_next::config::legacy())?
            .into_response(),
    )
}

/// Serialization used for all network requests for non-raft-internal traffic and types.
/// # Errors
/// - [`Error::Bincode`] - if `value` cannot be serialized with bincode-next
#[inline]
pub fn serialize_network<T: Encode>(value: &T) -> Result<Vec<u8>, Error> {
    Ok(serialize(value)?)
}

#[inline]
fn validate_secret(state: &AppStateExt, headers: &HeaderMap) -> Result<(), Error> {
    validate_bearer(&state.secret_api, headers)
}

/// Validate a request's `Authorization` header against a node's API secret.
///
/// The value has to be `Bearer <secret_api>` and the secret is compared in constant time. A missing
/// header, a raw secret without the scheme, and any other token are all errors: there is exactly one
/// accepted shape, so anything that authenticates does it the intended way.
pub(crate) fn validate_bearer(secret_api: &str, headers: &HeaderMap) -> Result<(), Error> {
    let Some(value) = headers.get(HEADER_NAME_SECRET) else {
        return Err(Error::Token("API Secret missing".into()));
    };

    // The scheme is matched case-insensitively, which is what the RFC requires for it.
    let value = value.as_bytes();
    let len = BEARER_SCHEME.len();
    let secret = match (value.get(..len), value.get(len..)) {
        (Some(prefix), Some(secret)) if prefix.eq_ignore_ascii_case(BEARER_SCHEME.as_bytes()) => {
            secret
        }
        _ => {
            return Err(Error::Token(
                "The `Authorization` header must be `Bearer <api_secret>`".into(),
            ));
        }
    };

    if constant_time_eq(secret_api.as_bytes(), secret) {
        Ok(())
    } else {
        Err(Error::Token("Invalid API Secret".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helpers::{deserialize_serde, serialize_serde};
    use axum::http::{HeaderName, header::AUTHORIZATION};
    use std::collections::{BTreeMap, BTreeSet};

    // One sample, spelled once per type config, so the layout check compares values that are equal
    // by construction. `Instant` fields stay `None`: their serde round trip is documented to be off
    // by up to a microsecond, so they can't take part in a byte-exact check - the aliases they are
    // built from are pinned by the guards above instead.
    macro_rules! sample_metrics {
        ($config:ty) => {{
            openraft::RaftMetrics::<$config> {
                running_state: Ok(()),
                id: 3,
                current_term: 7,
                vote: openraft::type_config::alias::VoteOf::<$config> {
                    leader_id: openraft::impls::leader_id_adv::LeaderId {
                        term: 7u64,
                        node_id: 3u64,
                    },
                    committed: true,
                },
                last_log_index: Some(11),
                local_committed: Some(openraft::type_config::alias::LogIdOf::<$config> {
                    leader_id: openraft::impls::leader_id_adv::LeaderId {
                        term: 7u64,
                        node_id: 3u64,
                    },
                    index: 11,
                }),
                cluster_committed: Some(openraft::type_config::alias::LogIdOf::<$config> {
                    leader_id: openraft::impls::leader_id_adv::LeaderId {
                        term: 6u64,
                        node_id: 2u64,
                    },
                    index: 9,
                }),
                committed: None,
                last_applied: Some(openraft::type_config::alias::LogIdOf::<$config> {
                    leader_id: openraft::impls::leader_id_adv::LeaderId {
                        term: 5u64,
                        node_id: 1u64,
                    },
                    index: 7,
                }),
                snapshot: None,
                purged: Some(openraft::type_config::alias::LogIdOf::<$config> {
                    leader_id: openraft::impls::leader_id_adv::LeaderId {
                        term: 1u64,
                        node_id: 0u64,
                    },
                    index: 1,
                }),
                state: openraft::ServerState::Leader,
                current_leader: Some(3),
                last_leader_contact: None,
                millis_since_quorum_ack: None,
                last_quorum_acked: None,
                membership_config: std::sync::Arc::new(
                    openraft::type_config::alias::StoredMembershipOf::<$config>::new(
                        None,
                        openraft::type_config::alias::MembershipOf::<$config>::new(
                            vec![BTreeSet::new()],
                            BTreeMap::<u64, crate::Node>::new(),
                        )
                        .unwrap(),
                    ),
                ),
                committed_membership_config: std::sync::Arc::new(
                    openraft::type_config::alias::StoredMembershipOf::<$config>::new(
                        None,
                        openraft::type_config::alias::MembershipOf::<$config>::new(
                            vec![BTreeSet::new()],
                            BTreeMap::<u64, crate::Node>::new(),
                        )
                        .unwrap(),
                    ),
                ),
                heartbeat: Some(BTreeMap::from([(3u64, None)])),
                replication: Some(BTreeMap::from([(
                    3u64,
                    Some(openraft::type_config::alias::LogIdOf::<$config> {
                        leader_id: openraft::impls::leader_id_adv::LeaderId {
                            term: 7u64,
                            node_id: 3u64,
                        },
                        index: 11,
                    }),
                )])),
            }
        }};
    }

    /// The runtime half of the `TypeConfigWire` guard: `RaftMetrics` is generic over the config, so
    /// Rust cannot express the identity as a `const` - only size and alignment above - and this test
    /// pins the layout itself by reading one config's bytes through another's type, both ways.
    #[expect(deprecated)]
    #[test]
    fn raft_metrics_layout_is_config_independent() {
        let wire_bytes = serialize_serde(&sample_metrics!(TypeConfigWire));

        // The samples are equal by construction, so identical bytes mean identical layouts. Each
        // direction is then proven through the decoder the shared code paths use.
        #[cfg(feature = "sqlite")]
        {
            type Sqlite = crate::store::state_machine::sqlite::TypeConfigSqlite;
            let group_bytes = serialize_serde(&sample_metrics!(Sqlite));
            assert_eq!(
                group_bytes, wire_bytes,
                "the sqlite group's metrics no longer read as the wire config's"
            );
            let read = deserialize_serde::<WireMetrics>(&group_bytes).unwrap();
            assert_eq!(serialize_serde(&read), group_bytes);
            let read = deserialize_serde::<openraft::RaftMetrics<Sqlite>>(&wire_bytes).unwrap();
            assert_eq!(serialize_serde(&read), group_bytes);
        }

        #[cfg(feature = "cache")]
        {
            type Cache = crate::store::state_machine::memory::TypeConfigCache;
            let group_bytes = serialize_serde(&sample_metrics!(Cache));
            assert_eq!(
                group_bytes, wire_bytes,
                "the cache group's metrics no longer read as the wire config's"
            );
            let read = deserialize_serde::<WireMetrics>(&group_bytes).unwrap();
            assert_eq!(serialize_serde(&read), group_bytes);
            let read = deserialize_serde::<openraft::RaftMetrics<Cache>>(&wire_bytes).unwrap();
            assert_eq!(serialize_serde(&read), group_bytes);
        }
    }

    const SECRET: &str = "SuperSecureSecret1337";

    fn auth(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        headers
    }

    /// The value the `reqwest` clients send: `bearer_auth` builds `Bearer <token>`.
    fn bearer(token: &str) -> String {
        format!("{BEARER_SCHEME}{token}")
    }

    /// The header name we send is the standard `Authorization`, which is the whole point of the
    /// change: tooling marks it as sensitive without anybody configuring it.
    #[test]
    fn header_name_secret_is_the_standard_authorization_header() {
        assert_eq!(HeaderName::from_static(HEADER_NAME_SECRET), AUTHORIZATION);
    }

    #[test]
    fn validate_bearer_accepts_the_bearer_token() {
        // The exact value every Hiqlite client sends.
        assert!(validate_bearer(SECRET, &auth(&bearer(SECRET))).is_ok());
        // The scheme is case-insensitive, the secret itself is not.
        assert!(validate_bearer(SECRET, &auth(&format!("bearer {SECRET}"))).is_ok());
        assert!(validate_bearer(SECRET, &auth(&format!("BEARER {SECRET}"))).is_ok());
        // The secret is the rest of the value, byte for byte - no trimming.
        assert!(validate_bearer(SECRET, &auth(&format!("Bearer {SECRET} "))).is_err());
    }

    #[test]
    fn validate_bearer_refuses_everything_else() {
        // The old header name carries nothing anymore.
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-api-secret"),
            HeaderValue::from_static(SECRET),
        );
        assert!(matches!(
            validate_bearer(SECRET, &headers),
            Err(Error::Token(msg)) if msg == "API Secret missing"
        ));

        // A raw secret without the scheme is refused, and the answer says what to send.
        assert!(matches!(
            validate_bearer(SECRET, &auth(SECRET)),
            Err(Error::Token(msg)) if msg == "The `Authorization` header must be `Bearer <api_secret>`"
        ));

        // The right shape with somebody else's secret.
        assert!(matches!(
            validate_bearer(SECRET, &auth("Bearer 0123456789abcdef")),
            Err(Error::Token(msg)) if msg == "Invalid API Secret"
        ));

        // A value that is only the scheme, or nothing at all, has no secret in it.
        assert!(validate_bearer(SECRET, &auth("Bearer")).is_err());
        assert!(validate_bearer(SECRET, &auth("Bearer ")).is_err());
        assert!(validate_bearer(SECRET, &auth("")).is_err());
    }
}
