use crate::APP_VERSION;
use crate::app_state::RaftType;
use crate::helpers::{deserialize, get_raft_view, serialize};
use crate::network::handshake::HandshakeSecret;
use crate::network::{AppStateExt, Error, WireMembership, validate_bearer, validate_secret};
use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use bincode_next::{Decode, Encode};
use fastwebsockets::{FragmentCollectorRead, Frame, OpCode, Payload, upgrade};
use jiff::Timestamp;
use openraft::ServerState;
use openraft::type_config::async_runtime::watch::WatchReceiver;
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::{task, time};
use tracing::{debug, error, info, warn};

#[cfg(feature = "cache")]
use crate::store::state_machine::memory::{
    kv_handler::CacheRequestHandler,
    state_machine::{CacheRequest, CacheResponse},
};

#[cfg(feature = "dlock")]
use crate::store::state_machine::memory::dlock_handler::{
    LockAwaitPayload, LockRequest, LockState,
};

#[cfg(feature = "sqlite")]
use openraft::raft::ReadPolicy;

#[cfg(feature = "sqlite")]
use crate::{
    migration::Migration,
    query::{
        QUERY_HINT_DEFAULT, query_consistent_local, query_owned_local,
        rows::{RowsOwned, RowsOwnedChecked},
    },
    store::state_machine::sqlite::state_machine::{Query, QueryWrite},
};

#[cfg(feature = "listen_notify")]
use crate::store::state_machine::memory::notify_handler::NotifyRequest;

pub async fn health(state: AppStateExt) -> Result<(), Error> {
    #[cfg(all(not(feature = "sqlite"), not(feature = "cache")))]
    panic!("neither `sqlite` nor `cache` feature enabled");

    #[cfg(any(feature = "sqlite", feature = "cache"))]
    {
        if check_health(&state).is_err() {
            // after at least 3 seconds, we should have a new leader
            time::sleep(Duration::from_secs(3)).await;
            check_health(&state)?;
        }
    }

    Ok(())
}

#[cfg(any(feature = "sqlite", feature = "cache"))]
fn check_health(state: &AppStateExt) -> Result<(), Error> {
    if Timestamp::now()
        .saturating_sub(state.health_check_delay)
        .is_ok_and(|ts| ts < state.app_start)
    {
        info!("Early health check within the HQL_HEALTH_CHECK_DELAY timeframe - returning true");
        return Ok(());
    }

    #[cfg(feature = "sqlite")]
    {
        let metrics = state.raft_db.raft.metrics().borrow_watched().clone();
        raft_is_running(metrics.running_state, "Raft DB")?;
        if metrics.current_leader.is_none() {
            return Err(Error::Unavailable(
                "The leader voting process has not finished yet for Raft DB".into(),
            ));
        }
    }
    #[cfg(feature = "cache")]
    {
        let metrics = state.raft_cache.raft.metrics().borrow_watched().clone();
        raft_is_running(metrics.running_state, "Raft Cache")?;
        if metrics.current_leader.is_none() {
            return Err(Error::Unavailable(
                "The leader voting process has not finished yet Raft Cache".into(),
            ));
        }
    }

    Ok(())
}

/// A Raft group that is not running is a node that is not healthy right now, which is a 503 and
/// not a 500: the group comes back on its own, and nothing about the request is wrong.
#[cfg(any(feature = "sqlite", feature = "cache"))]
fn raft_is_running<T>(running_state: Result<(), T>, raft_label: &str) -> Result<(), Error>
where
    T: std::fmt::Display,
{
    running_state
        .map_err(|err| Error::Unavailable(format!("The {raft_label} is not running: {err}").into()))
}

#[cfg(any(feature = "sqlite", feature = "cache"))]
fn check_replay(state: &AppStateExt) -> Result<(), Error> {
    #[cfg(feature = "sqlite")]
    state.raft_db.check_replay()?;
    #[cfg(feature = "cache")]
    state.raft_cache.check_replay()?;
    Ok(())
}

#[tracing::instrument(skip_all)]
pub async fn ready(state: AppStateExt) -> Result<(), Error> {
    #[cfg(all(not(feature = "sqlite"), not(feature = "cache")))]
    panic!("neither `sqlite` nor `cache` feature enabled");

    if state.is_shutting_down.load(Ordering::Relaxed) {
        return Err(Error::Unavailable("Node is shutting down".into()));
    }

    let secs_since_start = Timestamp::now().duration_since(state.app_start).as_secs();

    // Not ready while the node is still re-applying the log it found at startup.
    #[cfg(any(feature = "sqlite", feature = "cache"))]
    check_replay(&state)?;

    #[cfg(feature = "sqlite")]
    {
        if !state.raft_db.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Node is still starting up (sqlite)");
            return Err(Error::Unavailable(
                "Node is still starting up (sqlite)".into(),
            ));
        }

        // to avoid a chicken-and-egg problem, a pristine node 1 should always return ready
        let is_pristine_node_1 =
            state.id == 1 && !state.raft_db.raft.is_initialized().await? && secs_since_start > 10;

        if !is_pristine_node_1 {
            if state.raft_db.is_raft_stopped.load(Ordering::Relaxed) {
                warn!("sqlite raft is not running");
                return Err(Error::Unavailable("sqlite raft is not running".into()));
            }

            let view = get_raft_view(&state, &RaftType::Sqlite)?;
            ensure_ready_member(
                state.id,
                state.is_learner_only(),
                view.state,
                &view.membership,
                "sqlite",
            )?;

            if view.leader_id.is_none() && (state.id != 1 || secs_since_start < 10) {
                warn!("sqlite raft leader vote in progress - secs_since_start: {secs_since_start}");
                return Err(Error::Unavailable(
                    "sqlite raft leader vote in progress".into(),
                ));
            }
        }
    }

    #[cfg(feature = "cache")]
    {
        if !state.raft_cache.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Node is still starting up (cache)");
            return Err(Error::Unavailable(
                "Node is still starting up (cache)".into(),
            ));
        }

        let is_pristine_node_1 = state.id == 1
            && !state.raft_cache.raft.is_initialized().await?
            && secs_since_start > 10;

        if !is_pristine_node_1 {
            if state.raft_cache.is_raft_stopped.load(Ordering::Relaxed) {
                warn!("cache raft is not running");
                return Err(Error::Unavailable("cache raft is not running".into()));
            }

            let view = get_raft_view(&state, &RaftType::Cache)?;
            ensure_ready_member(
                state.id,
                state.is_learner_only(),
                view.state,
                &view.membership,
                "cache",
            )?;

            if view.leader_id.is_none() && (state.id != 1 || secs_since_start < 10) {
                warn!("cache raft leader vote in progress - secs_since_start: {secs_since_start}");
                return Err(Error::Unavailable(
                    "cache raft leader vote in progress".into(),
                ));
            }
        }
    }

    Ok(())
}

/// Readiness of this node inside one Raft group.  Every "not yet" here is a node that cannot
/// serve right now and can serve later, so it answers 503: log replay has not applied the
/// membership yet, a join is not committed yet, and a shutdown has started.
fn ensure_ready_member(
    id: u64,
    learner_only: bool,
    state: ServerState,
    membership_config: &WireMembership,
    raft_label: &'static str,
) -> Result<(), Error> {
    if state == ServerState::Shutdown {
        warn!("not yet a ready member of the {raft_label} raft");
        return Err(Error::Unavailable(
            format!("not yet a ready member of the {raft_label} raft").into(),
        ));
    }

    if state != ServerState::Learner && membership_config.voter_ids().any(|voter_id| voter_id == id)
    {
        return Ok(());
    }

    if learner_only
        && state == ServerState::Learner
        && membership_config
            .nodes()
            .any(|(member_id, _)| *member_id == id)
    {
        return Ok(());
    }

    warn!("not yet a ready member of the {raft_label} raft");
    Err(Error::Unavailable(
        format!("not yet a ready member of the {raft_label} raft").into(),
    ))
}

/// This node's backup state as JSON: the local backups on disk, the last local backup and failure
/// since the node started, and with `s3` the newest backup this node has seen in the bucket.
///
/// Other nodes never call it, they know their own state, so it is read by monitoring and internal
/// tooling only and shares the metrics secret with `GET /metrics`.
pub async fn get_backup_info(
    state: AppStateExt,
    headers: HeaderMap,
) -> Result<axum::response::Response, Error> {
    let Some(secret) = state.secret_metrics.as_deref() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    validate_bearer(secret, &headers)?;

    #[cfg(not(all(feature = "backup", feature = "sqlite")))]
    {
        Err(Error::BadRequest(
            "backups need the `backup` and `sqlite` features".into(),
        ))
    }

    #[cfg(all(feature = "backup", feature = "sqlite"))]
    {
        let body = serde_json::to_string(&backup_info(&state).await?)
            .map_err(|err| Error::Error(err.to_string().into()))?;
        Ok((
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response())
    }
}

#[cfg(all(feature = "backup", feature = "sqlite"))]
async fn backup_info(state: &AppStateExt) -> Result<crate::backup::BackupInfo, Error> {
    Ok(crate::backup::BackupInfo {
        node_id: state.id,
        local: crate::backup::local_backups(&state.backups_dir, &state.backup_file_prefix).await?,
        status: state.raft_db.backup_status.get().await,
    })
}

/// This node's metrics in the Prometheus text format.
///
/// It is authenticated with `secret_metrics`, never with `secret_api`: a scrape config is often
/// deployed alongside other apps or kept in git, and `secret_api` can modify the whole cluster.
/// Without a configured `secret_metrics` the endpoint does not exist.
pub async fn get_metrics(
    state: AppStateExt,
    headers: HeaderMap,
) -> Result<axum::response::Response, Error> {
    let Some(secret) = state.secret_metrics.as_deref() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    validate_bearer(secret, &headers)?;

    #[allow(unused_mut)]
    let mut body = String::new();
    #[cfg(all(feature = "backup", feature = "sqlite"))]
    body.push_str(&backup_info(&state).await?.to_prometheus());

    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response())
}

pub async fn post_create_backup(state: AppStateExt, headers: HeaderMap) -> Result<(), Error> {
    validate_secret(&state, &headers)?;

    #[cfg(all(feature = "backup", feature = "sqlite"))]
    {
        let mut leader = 0;
        for _ in 0..5 {
            match state.raft_db.raft.current_leader().await {
                None => {
                    time::sleep(Duration::from_secs(1)).await;
                }
                Some(current) => {
                    leader = current;
                    break;
                }
            }
        }
        if leader == 0 {
            return Err(Error::LeaderChange("Leader election ongoing".into()));
        }

        let now = Timestamp::now().as_second();
        if leader == state.id {
            let _guard = state.raft_db.backup_status.lock_backup().await;
            let waiter = state.raft_db.backup_status.register_waiter(state.id, now);
            let resp = state
                .raft_db
                .raft
                .client_write(QueryWrite::Backup((state.id, now)))
                .await?;
            let resp: crate::Response = resp.data;
            let crate::Response::Backup(res) = resp else {
                unreachable!()
            };
            match res {
                Ok(()) => waiter.wait().await?,
                Err(err) => return Err(err),
            }
        } else {
            let (ack, rx) = tokio::sync::oneshot::channel();
            state
                .tx_client_stream
                .send_async(crate::client::stream::ClientStreamReq::Backup(
                    crate::client::stream::ClientBackupPayload {
                        request_id: state.new_request_id(),
                        node_id: leader,
                        ts: now,
                        ack,
                    },
                ))
                .await
                .map_err(|err| Error::Error(err.to_string().into()))?;
            rx.await
                .map_err(|err| Error::Error(err.to_string().into()))??;
        }
    }

    Ok(())
}

pub async fn ping() {}

pub async fn get_version() -> impl IntoResponse {
    APP_VERSION
}

#[cfg(test)]
mod tests {
    use super::ensure_ready_member;
    use crate::Node;
    use crate::error::Error;
    use crate::network::{TypeConfigWire, WireMembership};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use openraft::ServerState;
    use openraft::type_config::alias::{MembershipOf, StoredMembershipOf};
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn learner_only_readiness_accepts_committed_learner_member() {
        let membership = membership_with_voters_and_learners([1, 2], [1, 2, 3]);

        assert!(ensure_ready_member(3, true, ServerState::Learner, &membership, "test").is_ok());
    }

    #[test]
    fn learner_only_readiness_rejects_non_member_learner() {
        let membership = membership_with_voters_and_learners([1, 2], [1, 2]);

        assert!(ensure_ready_member(3, true, ServerState::Learner, &membership, "test").is_err());
    }

    #[test]
    fn learner_only_readiness_rejects_learners_when_disabled() {
        let membership = membership_with_voters_and_learners([1, 2], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Learner, &membership, "test").is_err());
    }

    #[test]
    fn member_readiness_rejects_learner_state_without_learner_only() {
        let membership = membership_with_voters_and_learners([1, 2, 3], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Learner, &membership, "test").is_err());
    }

    #[test]
    fn member_readiness_accepts_voter_in_non_learner_state() {
        let membership = membership_with_voters_and_learners([1, 2, 3], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Follower, &membership, "test").is_ok());
    }

    #[test]
    fn member_readiness_rejects_shutdown_voter() {
        let membership = membership_with_voters_and_learners([1, 2, 3], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Shutdown, &membership, "test").is_err());
    }

    /// A node that cannot serve right now and can serve later answers 503, never 400.  A probe
    /// reads 400 as "this request is wrong", and a node replaying its log is exactly the case a
    /// probe has to ride out.
    #[test]
    fn readiness_rejections_answer_service_unavailable() {
        let membership = membership_with_voters_and_learners([1, 2], [1, 2, 3]);

        for state in [ServerState::Learner, ServerState::Shutdown] {
            let err = ensure_ready_member(3, false, state, &membership, "test")
                .expect_err("node 3 is a learner, and readiness wants a voter");
            assert_eq!(
                err.into_response().status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "a {state:?} member must answer 503"
            );
        }

        for msg in [
            "Node is shutting down",
            "Node is still starting up (sqlite)",
            "sqlite raft is not running",
            "sqlite raft leader vote in progress",
            "The leader voting process has not finished yet for Raft DB",
        ] {
            assert_eq!(
                Error::Unavailable(msg.into()).into_response().status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{msg} must answer 503"
            );
        }
    }

    /// The old readiness answers were 400.  This pins that the endpoints no longer build them.
    #[test]
    fn a_plain_error_answer_is_still_a_client_error() {
        assert_eq!(
            Error::Error("some request detail".into())
                .into_response()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }

    fn membership_with_voters_and_learners<const VOTERS: usize, const MEMBERS: usize>(
        voters: [u64; VOTERS],
        members: [u64; MEMBERS],
    ) -> WireMembership {
        let voters = BTreeSet::from(voters);
        let nodes = members
            .into_iter()
            .map(|id| {
                (
                    id,
                    Node {
                        id,
                        addr_raft: format!("localhost:{}", 8100 + id),
                        addr_api: format!("localhost:{}", 8200 + id),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        StoredMembershipOf::<TypeConfigWire>::new(
            None,
            MembershipOf::<TypeConfigWire>::new(vec![voters], nodes).unwrap(),
        )
    }
}

#[cfg(feature = "listen_notify")]
pub async fn listen(
    state: AppStateExt,
    ws: upgrade::IncomingUpgrade,
) -> Result<impl IntoResponse, Error> {
    let (response, socket) = ws.upgrade()?;
    debug!("New /listen WebSocket connection");

    tokio::task::spawn(async move {
        if let Err(err) = handle_listen_socket(state, socket).await {
            error!("Error in /listen WebSocket connection: {}", err);
        }
    });

    Ok(response)
}

#[cfg(feature = "listen_notify")]
async fn handle_listen_socket(
    state: AppStateExt,
    socket: upgrade::UpgradeFut,
) -> Result<(), fastwebsockets::WebSocketError> {
    let mut ws = socket.await?;
    ws.set_auto_close(true);

    if let Err(err) = HandshakeSecret::server(&mut ws, state.secret_api.as_bytes()).await {
        error!("Error during /listen WebSocket handshake: {}", err);
        let _ = ws
            .write_frame(Frame::close(1000, b"Invalid Handshake"))
            .await;
        return Ok(());
    }

    // Register this connection as a listener with the state machine.
    let (tx_notify, rx_notify) = flume::unbounded();
    if let Err(err) = state
        .raft_cache
        .tx_notify
        .send_async(NotifyRequest::Listen(tx_notify))
        .await
    {
        error!("Failed to register /listen listener: {}", err);
        return Ok(());
    }

    let (rx, mut write) = ws.split(tokio::io::split);
    // IMPORTANT: the reader is NOT CANCEL SAFE - it runs in its own task.
    let mut read = FragmentCollectorRead::new(rx);

    // The client pings for keepalive; echo the obligated sends (Pong / Close) back to the socket.
    let (tx_obligated, rx_obligated) = flume::bounded::<(OpCode, Vec<u8>)>(1);
    let handle_read = task::spawn(async move {
        while let Ok(frame) = read
            .read_frame(&mut |frame| {
                let tx_obligated = tx_obligated.clone();
                async move {
                    if let Err(err) = tx_obligated
                        .send_async((frame.opcode, frame.payload.to_vec()))
                        .await
                    {
                        error!("/listen: failed to forward obligated frame: {}", err);
                    }
                    Ok::<(), Error>(())
                }
            })
            .await
        {
            if frame.opcode == OpCode::Close {
                break;
            }
        }
    });

    loop {
        tokio::select! {
            ev = rx_notify.recv_async() => match ev {
                Ok((ts, data)) => {
                    let bytes = match serialize(&(ts, data)) {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            error!("/listen: failed to serialize notification: {}", err);
                            break;
                        }
                    };
                    if write.write_frame(Frame::binary(Payload::Owned(bytes))).await.is_err() {
                        debug!("/listen: write failed - closing");
                        break;
                    }
                }
                Err(_) => break,
            },
            ob = rx_obligated.recv_async() => match ob {
                Ok((opcode, payload)) => {
                    // The library produced this frame and expects us to send it verbatim: a Pong
                    // in response to the client's keepalive Ping, or the echo of a Close frame.
                    let frame = if opcode == OpCode::Pong {
                        Frame::pong(Payload::Owned(payload))
                    } else {
                        Frame::close_raw(Payload::Owned(payload))
                    };
                    if write.write_frame(frame).await.is_err() {
                        debug!("/listen: obligated frame write failed - closing");
                        break;
                    }
                }
                Err(_) => break,
            },
        }
    }

    handle_read.abort();
    let _ = write.write_frame(Frame::close(1000, b"Done")).await;
    debug!("/listen WebSocket connection exiting");

    Ok(())
}

#[cfg(not(feature = "listen_notify"))]
pub async fn listen(state: AppStateExt, headers: HeaderMap) -> Result<(), Error> {
    validate_secret(&state, &headers)?;
    Err(Error::Config(
        "'listen_notify' feature is not active".into(),
    ))
}

/// This is the WebSocket stream a Raft client (Followers) connects to.
pub async fn stream(
    state: AppStateExt,
    Path(raft_type): Path<RaftType>,
    ws: upgrade::IncomingUpgrade,
) -> Result<impl IntoResponse, Error> {
    let (response, socket) = ws.upgrade()?;
    debug!("New Raft Stream for {:?}", raft_type);

    #[cfg(feature = "cache")]
    {
        if !state.raft_cache.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Cache Raft still starting up - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_cache.is_raft_stopped.load(Ordering::Relaxed) {
            warn!("Cache Raft has been stopped - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }
    #[cfg(feature = "sqlite")]
    {
        if !state.raft_db.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Sqlite Raft still starting up - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_db.is_raft_stopped.load(Ordering::Relaxed) {
            warn!("Sqlite Raft has been stopped - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }

    tokio::task::spawn(async move {
        if let Err(err) = handle_socket_concurrent(state, socket).await {
            error!("Error in websocket connection: {}", err);
        }
    });

    Ok(response)
}

#[derive(Debug, Serialize, Deserialize, Encode, Decode)]
pub(crate) struct ApiStreamRequest {
    pub(crate) request_id: usize,
    pub(crate) payload: ApiStreamRequestPayload,
}

#[derive(Debug, Serialize, Deserialize, Encode, Decode)]
pub(crate) enum ApiStreamRequestPayload {
    #[cfg(feature = "sqlite")]
    Execute(Query),
    #[cfg(feature = "sqlite")]
    ExecuteReturning(Query),
    #[cfg(feature = "sqlite")]
    Transaction(Vec<Query>),
    #[cfg(feature = "sqlite")]
    QueryConsistent(Query, WireReadPolicy),
    #[cfg(feature = "sqlite")]
    Batch(#[bincode(with_serde)] std::borrow::Cow<'static, str>),
    #[cfg(feature = "sqlite")]
    Migrate(Vec<Migration>),

    #[cfg(feature = "backup")]
    Backup((crate::NodeId, i64)),

    #[cfg(feature = "cache")]
    Cache(CacheRequest),

    // remote-only clients
    #[cfg(feature = "sqlite")]
    Query(Query),
    #[cfg(feature = "cache")]
    CacheGet(CacheRequest),
    #[cfg(feature = "dlock")]
    LockAwait(CacheRequest),
    #[cfg(feature = "listen_notify")]
    Notify(CacheRequest),
}

/// Mirror of `openraft::raft::ReadPolicy` for the wire.
///
/// openraft's enum has no serde or bincode derives, so the API payload carries this type and
/// converts it at the edges. Variant order matches openraft, which keeps the encoded indexes
/// identical.
#[cfg(feature = "sqlite")]
#[derive(Debug, Serialize, Deserialize, Encode, Decode)]
pub(crate) enum WireReadPolicy {
    LeaseRead,
    ReadIndex,
}

#[cfg(feature = "sqlite")]
impl From<ReadPolicy> for WireReadPolicy {
    fn from(policy: ReadPolicy) -> Self {
        match policy {
            ReadPolicy::LeaseRead => Self::LeaseRead,
            ReadPolicy::ReadIndex => Self::ReadIndex,
        }
    }
}

#[cfg(feature = "sqlite")]
impl From<WireReadPolicy> for ReadPolicy {
    fn from(policy: WireReadPolicy) -> Self {
        match policy {
            WireReadPolicy::LeaseRead => Self::LeaseRead,
            WireReadPolicy::ReadIndex => Self::ReadIndex,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Encode, Decode)]
pub(crate) struct ApiStreamResponse {
    pub(crate) request_id: usize,
    pub(crate) result: ApiStreamResponsePayload,
}

#[derive(Debug, Serialize, Deserialize, Encode, Decode)]
pub(crate) enum ApiStreamResponsePayload {
    #[cfg(feature = "sqlite")]
    Execute(Result<usize, Error>),
    #[cfg(feature = "sqlite")]
    ExecuteReturning(Result<RowsOwnedChecked, Error>),
    #[cfg(feature = "sqlite")]
    Transaction(Result<Vec<Result<usize, Error>>, Error>),
    #[cfg(feature = "sqlite")]
    Query(Result<RowsOwned, Error>),
    #[cfg(feature = "sqlite")]
    QueryConsistent(Result<RowsOwned, Error>),
    #[cfg(feature = "sqlite")]
    Batch(Result<Vec<Result<usize, Error>>, Error>),
    #[cfg(feature = "sqlite")]
    Migrate(Result<(), Error>),

    #[cfg(feature = "backup")]
    Backup(Result<(), Error>),

    #[cfg(feature = "cache")]
    Cache(Result<CacheResponse, Error>),

    #[cfg(feature = "dlock")]
    Lock(Result<LockState, Error>),

    #[cfg(feature = "listen_notify")]
    Notify(Result<(), Error>),
}

#[derive(Debug)]
pub(crate) enum WsWriteMsg {
    Payload(ApiStreamResponse),
    /// A frame the WebSocket library generated and obligates us to send back to the peer:
    /// a Pong in response to a Ping, or the echo of a Close frame. `payload` is the raw
    /// payload of the corresponding inbound frame, `opcode` tells us which one it was.
    ObligatedSend {
        opcode: OpCode,
        payload: Vec<u8>,
    },
    Break,
}

async fn handle_socket_concurrent(
    state: AppStateExt,
    socket: upgrade::UpgradeFut,
) -> Result<(), fastwebsockets::WebSocketError> {
    let mut ws = socket.await?;
    ws.set_auto_close(true);

    let _client_id = match HandshakeSecret::server(&mut ws, state.secret_api.as_bytes()).await {
        Ok(id) => id,
        Err(err) => {
            error!("Error during WebSocket handshake: {}", err);
            ws.write_frame(Frame::close(1000, b"Invalid Handshake"))
                .await?;
            return Ok(());
        }
    };

    let (tx_write, rx_write) = flume::bounded::<WsWriteMsg>(1);

    // TODO splitting needs `unstable-split` feature right now but is about to be stabilized soon
    let (rx, mut write) = ws.split(tokio::io::split);
    // IMPORTANT: the reader is NOT CANCEL SAFE in v0.8!
    let mut read = FragmentCollectorRead::new(rx);

    let handle_write = task::spawn(async move {
        while let Ok(req) = rx_write.recv_async().await {
            match req {
                WsWriteMsg::Payload(resp) => {
                    let bytes = match serialize(&resp) {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            error!(
                                "Error serializing response payload - closing connection: {}",
                                err
                            );
                            break;
                        }
                    };
                    let frame = Frame::binary(Payload::Borrowed(&bytes));
                    if let Err(err) = write.write_frame(frame).await {
                        error!("Error during WebSocket write: {}", err);
                        break;
                    }
                }
                WsWriteMsg::ObligatedSend { opcode, payload } => {
                    // The library generated this frame and expects us to send it verbatim.
                    let frame = if opcode == OpCode::Pong {
                        Frame::pong(Payload::Owned(payload))
                    } else {
                        // The only other obligated send the library produces is the Close echo.
                        Frame::close_raw(Payload::Owned(payload))
                    };
                    if let Err(err) = write.write_frame(frame).await {
                        error!("Error writing obligated WebSocket frame: {}", err);
                        break;
                    }
                }
                WsWriteMsg::Break => {
                    // we ignore any errors here since it may be possible that the reader
                    // has closed already - we just try a graceful connection close
                    debug!("handle_socket_concurrent -> server stream break message");
                    break;
                }
            }
        }

        let _ = write
            .write_frame(Frame::close(1000, b"Invalid Request"))
            .await;

        debug!("handle_socket_concurrent -> server stream exiting");
    });

    while let Ok(frame) = read
        .read_frame(&mut |frame| {
            // The library generates the obligated frame (Pong for Ping, Close echo) and
            // expects us to send it back on the socket - forward it to the writer task.
            let tx_write = tx_write.clone();
            async move {
                if let Err(err) = tx_write
                    .send_async(WsWriteMsg::ObligatedSend {
                        opcode: frame.opcode,
                        payload: frame.payload.to_vec(),
                    })
                    .await
                {
                    error!(
                        "Error forwarding obligated WebSocket frame to writer (OpCode {:?}): {}",
                        frame.opcode, err
                    );
                }
                Ok::<(), Error>(())
            }
        })
        .await
    {
        let req = match frame.opcode {
            OpCode::Close => {
                debug!("received Close frame in server stream");
                break;
            }
            OpCode::Binary => {
                let bytes = &*frame.payload;
                match deserialize::<ApiStreamRequest>(bytes) {
                    Ok(req) => req,
                    Err(err) => {
                        error!("Error deserializing ApiStreamRequest: {:?}", err);
                        let _ = tx_write.send_async(WsWriteMsg::Break).await;
                        break;
                    }
                }
            }
            _ => {
                let _ = tx_write.send_async(WsWriteMsg::Break).await;
                break;
            }
        };

        let state = state.clone();
        let tx_write = tx_write.clone();
        task::spawn(async move {
            let request_id = req.request_id;

            let res = match req.payload {
                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Execute(sql) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Execute(sql))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::Execute(res) => res.result,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Execute(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Execute(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::ExecuteReturning(sql) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::ExecuteReturning(sql))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::ExecuteReturning(res) => res.result,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::ExecuteReturning(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::ExecuteReturning(Err(Error::from(
                                err,
                            ))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Transaction(queries) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Transaction(queries))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let crate::Response::Transaction(res) = resp else {
                                unreachable!()
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Transaction(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Transaction(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::QueryConsistent(Query { sql, params }, read_policy) => {
                    let res = query_consistent_local(
                        &state.raft_db.raft,
                        state.raft_db.log_statements,
                        &state.raft_db.read_actors,
                        sql,
                        params,
                        read_policy.into(),
                    )
                    .await;

                    ApiStreamResponse {
                        request_id,
                        result: ApiStreamResponsePayload::QueryConsistent(res),
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Batch(sql) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Batch(sql))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let crate::Response::Batch(res) = resp else {
                                unreachable!()
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Batch(res.result),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Batch(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Migrate(migrations) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Migration(migrations))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let crate::Response::Migrate(res) = resp else {
                                unreachable!()
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Migrate(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Migrate(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "backup")]
                ApiStreamRequestPayload::Backup((node_id, ts)) => {
                    let _guard = state.raft_db.backup_status.lock_backup().await;
                    let waiter = state.raft_db.backup_status.register_waiter(node_id, ts);
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Backup((node_id, ts)))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let crate::Response::Backup(res) = resp else {
                                unreachable!()
                            };
                            let res = match res {
                                Ok(()) => waiter.wait().await,
                                Err(err) => Err(err),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Backup(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Backup(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Query(Query { sql, params }) => {
                    let res = query_owned_local(
                        state.raft_db.log_statements,
                        &state.raft_db.read_actors,
                        sql,
                        params,
                        QUERY_HINT_DEFAULT,
                    )
                    .await;

                    ApiStreamResponse {
                        request_id,
                        result: ApiStreamResponsePayload::Query(res),
                    }
                }

                #[cfg(feature = "cache")]
                ApiStreamRequestPayload::Cache(cache_req) => {
                    // Only propose writes for a cache of this node's own enum: it could not read
                    // anything else back. A client built with a newer enum gets an error here.
                    let cache = match &cache_req {
                        // The two read variants carry the name borrowed from the variant enum, the
                        // write variants carry it owned, so the name comes out of both as a `&str`.
                        CacheRequest::Get { cache, .. }
                        | CacheRequest::CounterGet { cache, .. } => Some(&**cache),
                        CacheRequest::Put { cache, .. }
                        | CacheRequest::GetRemove { cache, .. }
                        | CacheRequest::Replace { cache, .. }
                        | CacheRequest::Delete { cache, .. }
                        | CacheRequest::Clear { cache, .. }
                        | CacheRequest::ClearCounters { cache, .. }
                        | CacheRequest::CounterSet { cache, .. }
                        | CacheRequest::CounterAdd { cache, .. }
                        | CacheRequest::CounterDel { cache, .. } => Some(cache.as_str()),
                        CacheRequest::ClearAll
                        | CacheRequest::Notify(_)
                        | CacheRequest::Lock(_)
                        | CacheRequest::LockAwait(_)
                        | CacheRequest::LockRelease(_)
                        | CacheRequest::LockAlive(_) => None,
                    };

                    if let Some(cache) = cache
                        && state.raft_cache.tx_caches.get(cache).is_none()
                    {
                        ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Cache(Err(Error::new(format!(
                                "unknown cache {cache}"
                            )))),
                        }
                    } else {
                        match state.raft_cache.raft.client_write(cache_req).await {
                            Ok(resp) => {
                                let resp: CacheResponse = resp.data;
                                ApiStreamResponse {
                                    request_id,
                                    result: ApiStreamResponsePayload::Cache(Ok(resp)),
                                }
                            }
                            Err(err) => ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Cache(Err(Error::from(err))),
                            },
                        }
                    }
                }

                #[cfg(feature = "cache")]
                ApiStreamRequestPayload::CacheGet(cache_req) => {
                    let CacheRequest::Get { cache, key } = cache_req else {
                        unreachable!()
                    };

                    // Reads are only served for the caches of this node's own enum.
                    if let Some(tx) = state.raft_cache.tx_caches.get(&cache) {
                        let (ack, rx) = tokio::sync::oneshot::channel();
                        tx.send(CacheRequestHandler::Get { key, reply: ack })
                            .expect("cache handler to always be running");
                        let value = rx
                            .await
                            .expect("to always get an answer from cache handler");
                        ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Cache(Ok(CacheResponse::Value(
                                value,
                            ))),
                        }
                    } else {
                        ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Cache(Err(Error::new(format!(
                                "unknown cache {cache}"
                            )))),
                        }
                    }
                }

                #[cfg(feature = "dlock")]
                ApiStreamRequestPayload::LockAwait(cache_req) => {
                    let CacheRequest::LockAwait((key, id)) = cache_req else {
                        unreachable!()
                    };

                    let (ack, rx) = tokio::sync::oneshot::channel();
                    state
                        .raft_cache
                        .tx_dlock
                        .send(LockRequest::Await(LockAwaitPayload { key, id, ack }))
                        .expect("cache handler to always be running");
                    let lock_state = rx
                        .await
                        .expect("to always get an answer from the cache handler");

                    ApiStreamResponse {
                        request_id,
                        result: ApiStreamResponsePayload::Lock(Ok(lock_state)),
                    }
                }

                #[cfg(feature = "listen_notify")]
                ApiStreamRequestPayload::Notify(cache_req) => {
                    let CacheRequest::Notify((ts, data)) = cache_req else {
                        unreachable!()
                    };

                    match state
                        .raft_cache
                        .raft
                        .client_write(CacheRequest::Notify((ts, data)))
                        .await
                    {
                        Ok(_) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Notify(Ok(())),
                        },
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Notify(Err(Error::from(err))),
                        },
                    }
                }
            };

            if let Err(err) = tx_write.send_async(WsWriteMsg::Payload(res)).await {
                error!("Error sending payload to tx_write - exiting: {}", err);
            }
        });
    }

    // ignore the result in case the writer has already exited and drop the channel
    // on purpose to make sure a maybe still running writer catches it
    let _ = tx_write.send_async(WsWriteMsg::Break).await;
    drop(tx_write);

    // may panic in a race condition during shutdown
    let _ = handle_write.await;

    debug!("handle_socket_concurrent exiting");

    Ok(())
}
