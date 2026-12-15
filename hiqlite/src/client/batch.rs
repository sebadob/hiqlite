use crate::client::helpers::await_channel_response;
use crate::client::stream::{ClientBatchPayload, ClientStreamReq};
use crate::network::api::ApiStreamResponsePayload;
use crate::store::state_machine::sqlite::state_machine::QueryWrite;
use crate::{Client, Error, Response};
use std::borrow::Cow;
use tokio::sync::oneshot;

impl Client {
    /// Takes an arbitrary SQL String with multiple queries and executes all of them as a batch.
    ///
    /// ```rust, ignore
    /// let mut results = client
    ///      .batch(
    ///          r#"
    ///          INSERT INTO test (id, num, description) VALUES
    ///              ('batch1', 1, "Batch desc 1"),
    ///              ('batch2', 2, "Batch desc 2"),
    ///              ('batch3', 3, "Batch desc 3");
    ///
    ///          DELETE FROM test WHERE id = 'id4';
    ///          "#,
    ///      )
    ///      .await?;
    ///
    ///  // we will receive a Vec with all the results
    ///  let rows_affected = results.remove(0)?;
    ///  assert_eq!(rows_affected, 3);
    ///  let rows_affected = results.remove(0)?;
    ///  assert_eq!(rows_affected, 1);
    /// ```
    ///
    /// **CAUTION:**
    /// The queries executed with this `.batch()` are **NOT PREPARED**!
    /// This means you **must validate and sanitize** the input manually.
    /// Executing unvalidated user input in a batch can open your app to SQL Injections!
    ///
    /// # Errors
    ///
    /// [`Error::RateLimit`] when the DB request rate limit is exhausted, and the [`Error`] of
    /// the batch write itself: a Raft write error like [`Error::ClientWriteErrorDb`],
    /// [`Error::Error`] when the request cannot be handed to the leader's stream,
    /// [`Error::Connect`] when its answer times out, and exactly one re-send after
    /// [`Error::LeaderChange`]. A batch applies as one transaction: a single statement that
    /// fails rolls the whole batch back, and the call answers a single `Err` with no database
    /// changes behind it.
    pub async fn batch<S>(&self, sql: S) -> Result<Vec<Result<usize, Error>>, Error>
    where
        S: Into<Cow<'static, str>>,
    {
        self.rate_limit_db().await?;

        let sql = sql.into();
        match self.batch_execute(sql.clone()).await {
            Ok(res) => Ok(res),
            Err(err) => {
                if self
                    .was_leader_update_error(
                        &err,
                        &self.inner.leader_db,
                        &self.inner.leader_lookup_db,
                        &self.inner.tx_client_db,
                    )
                    .await
                {
                    self.batch_execute(sql).await
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn batch_execute(
        &self,
        sql: Cow<'static, str>,
    ) -> Result<Vec<Result<usize, Error>>, Error> {
        if let Some(state) = self.is_leader_db_with_state() {
            let res = Self::client_write_local(&state.raft_db.raft, QueryWrite::Batch(sql)).await?;
            let resp: Response = res.data;
            match resp {
                Response::Batch(res) => res.result,
                _ => unreachable!(),
            }
        } else {
            let (ack, rx) = oneshot::channel();
            self.inner
                .tx_client_db
                .send_async(ClientStreamReq::Batch(ClientBatchPayload {
                    request_id: self.new_request_id(),
                    sql,
                    ack,
                }))
                .await
                .map_err(|err| Error::Error(err.to_string().into()))?;
            let res = await_channel_response(rx).await??;
            match res {
                ApiStreamResponsePayload::Batch(res) => res,
                _ => unreachable!(),
            }
        }
    }
}
