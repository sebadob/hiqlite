use crate::Node;
use crate::NodeId;
use crate::app_state::RaftType;
use crate::dto::{DtoSnapshotMeta, DtoVote};
use crate::helpers::{deserialize, serialize};
use crate::network::raft_server::{
    RaftStreamRequest, RaftStreamResponse, RaftStreamResponsePayload, RequestKind,
    SnapshotWireRequest,
};
use crate::network::{
    ChunkAssembler, WIRE_CHUNK_BYTES, WireChunk, WireEnvelope, WireSnapshotMeta, WireVote,
    WriteQueue, web_socket_connect,
};
#[cfg(feature = "sqlite")]
use crate::store::state_machine::sqlite::snapshot_builder::LeasedSnapshot;
use fastwebsockets::{FragmentCollectorRead, Frame, OpCode, Payload, WebSocketWrite};
#[cfg(not(feature = "sequential-raft-network"))]
use futures_util::Stream;
#[cfg(not(feature = "sequential-raft-network"))]
use futures_util::StreamExt;
#[cfg(not(feature = "sequential-raft-network"))]
use futures_util::stream;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use openraft::errors::RPCError;
use openraft::errors::Unreachable;
use std::future::Future;
use std::sync::Arc;
#[cfg(not(feature = "sequential-raft-network"))]
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::ReadHalf;
use tokio::io::WriteHalf;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::{select, task, time};
use tracing::{debug, error, info, warn};

#[cfg(feature = "cache")]
use crate::store::state_machine::memory::TypeConfigCache;

#[cfg(feature = "sqlite")]
use crate::store::state_machine::sqlite::TypeConfigSqlite;

#[cfg(any(feature = "cache", feature = "sqlite"))]
use crate::Error;
#[cfg(not(feature = "sequential-raft-network"))]
use openraft::base::{BoxFuture, BoxStream};
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::entry::RaftEntry;
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::errors::RaftError;
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::errors::ReplicationClosed;
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::errors::StreamingError;
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, TransferLeaderRequest,
    TransferLeaderResponse, VoteRequest, VoteResponse,
};
#[cfg(not(feature = "sequential-raft-network"))]
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::type_config::alias::LogIdOf;
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::type_config::alias::{SnapshotOf, VoteOf};
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::{OptionalSend, RaftTypeConfig};

/// How many times longer than a plain chunk the last chunk of a snapshot may take. Its answer comes
/// only after the follower has restored its whole state from the snapshot, which grows with the size
/// of the database and not with the network.
#[cfg(any(feature = "cache", feature = "sqlite"))]
const SNAPSHOT_INSTALL_TTL_FACTOR: u32 = 10;

/// The shortest deadline for one snapshot chunk, whatever `install_snapshot_timeout` says. With a
/// deadline of `0` no chunk could ever be answered in time, and the leader would reconnect and send
/// the snapshot again in an endless loop.
#[cfg(any(feature = "cache", feature = "sqlite"))]
const SNAPSHOT_CHUNK_TTL_MIN: Duration = Duration::from_secs(1);

/// The answer of one group's `AppendEntries` RPC, as it travels back over the wire.
type AppendAnswer<C> = Result<AppendResult<C>, RaftError<C>>;

/// The way back to a caller that is waiting for one request's answer, handed over with the request.
type Ack = oneshot::Sender<Result<RaftStreamResponsePayload, Error>>;

/// The boxed answer stream openraft's `stream_append` expects from a transport.
#[cfg(not(feature = "sequential-raft-network"))]
type AppendStream<'s, C> = BoxStream<'s, Result<AppendResult<C>, RPCError<C>>>;

/// What opening that stream answers: the stream itself, or the reason it never opened.
#[cfg(not(feature = "sequential-raft-network"))]
type OpenAppendStream<'s, C> = Result<AppendStream<'s, C>, RPCError<C>>;

/// One answer of a replication stream, and whether it acknowledges the whole request it answers.
#[cfg(not(feature = "sequential-raft-network"))]
type StreamAnswerOf<C> = (Result<AppendResult<C>, RPCError<C>>, bool);

/// The answer of one request of a replication stream, together with the end of the log range the
/// request carried. That end travels with the answer because the stream pairs nothing: the
/// connection hands the answers over in request order, and only an answer that acknowledges it lets
/// the session go on.
#[cfg(not(feature = "sequential-raft-network"))]
pub(crate) struct StreamAnswer<C: RaftTypeConfig> {
    payload: Result<RaftStreamResponsePayload, Error>,
    last_log_id: Option<LogIdOf<C>>,
}

/// The answer channel of one replication stream, plus the end of the log range of its request.
#[cfg(not(feature = "sequential-raft-network"))]
pub(crate) struct StreamAck<C: RaftTypeConfig> {
    sender: flume::Sender<StreamAnswer<C>>,
    last_log_id: Option<LogIdOf<C>>,
}

#[cfg(not(feature = "sequential-raft-network"))]
impl<C: RaftTypeConfig> StreamAck<C> {
    /// Hand over the answer of the request this ack belongs to.
    #[inline]
    fn answer(self, payload: Result<RaftStreamResponsePayload, Error>) -> bool {
        self.sender
            .send(StreamAnswer {
                payload,
                last_log_id: self.last_log_id,
            })
            .is_ok()
    }
}

/// Where the answer of one request goes back to.
pub(crate) enum AckTarget {
    /// A single RPC caller waiting for exactly this answer.
    Call(Ack),
    /// The replication stream that sent this `AppendEntries` to the DB group.
    #[cfg(not(feature = "sequential-raft-network"))]
    #[cfg(feature = "sqlite")]
    AppendDb(StreamAck<TypeConfigSqlite>),
    /// The replication stream that sent this `AppendEntries` to the cache group.
    #[cfg(not(feature = "sequential-raft-network"))]
    #[cfg(feature = "cache")]
    AppendCache(StreamAck<TypeConfigCache>),
}

impl std::fmt::Debug for AckTarget {
    /// The target is a channel, not data, and it travels inside `RaftRequest`, which the send path
    /// logs - naming the target is all a log line can use there.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Call(_) => f.write_str("ack caller"),
            #[cfg(not(feature = "sequential-raft-network"))]
            #[cfg(feature = "sqlite")]
            Self::AppendDb(_) => f.write_str("ack append stream"),
            #[cfg(not(feature = "sequential-raft-network"))]
            #[cfg(feature = "cache")]
            Self::AppendCache(_) => f.write_str("ack append stream"),
        }
    }
}

impl AckTarget {
    /// Hand one answer to its owner. `false` when that owner is gone, which is the normal end of a
    /// replication stream: openraft stops consuming answers the moment its session ends.
    #[inline]
    fn deliver(self, payload: RaftStreamResponsePayload) -> bool {
        match self {
            AckTarget::Call(ack) => ack.send(Ok(payload)).is_ok(),
            #[cfg(not(feature = "sequential-raft-network"))]
            #[cfg(feature = "sqlite")]
            AckTarget::AppendDb(ack) => ack.answer(Ok(payload)),
            #[cfg(not(feature = "sequential-raft-network"))]
            #[cfg(feature = "cache")]
            AckTarget::AppendCache(ack) => ack.answer(Ok(payload)),
        }
    }

    /// Fail the request because the connection it was sent on is gone. A replication stream gets
    /// the failure as an answer, which is how its stream learns that the connection ended.
    fn fail(self, err: Error) {
        match self {
            AckTarget::Call(ack) => {
                let _ = ack.send(Err(err));
            }
            #[cfg(not(feature = "sequential-raft-network"))]
            #[cfg(feature = "sqlite")]
            AckTarget::AppendDb(ack) => {
                let _ = ack.answer(Err(err));
            }
            #[cfg(not(feature = "sequential-raft-network"))]
            #[cfg(feature = "cache")]
            AckTarget::AppendCache(ack) => {
                let _ = ack.answer(Err(err));
            }
        }
    }
}

const INFLIGHT_CAPACITY: usize = 16;
const MIN_HEARTBEAT_INTERVAL_MS: u64 = 10;
const RECONNECT_FAST_RETRIES: u32 = 5;
const RECONNECT_SLOW_INTERVAL_MS: u64 = 1_000;
#[cfg(not(feature = "sequential-raft-network"))]
const DEFAULT_INFLIGHT_APPENDS: usize = 8;

/// Requests one replication stream may have on its connection before it waits for an answer.
///
/// openraft expects a pipelined transport to apply its own backpressure: its request stream is
/// open-ended, and `max_payload_entries` only clamps the entries of a single request. Every unary
/// RPC of the group rides the same connection as the stream, and the follower answers a connection
/// in the order it received its requests, so a stream without a window pushes its backlog in front
/// of the leader's heartbeats, which are stream requests of their own.
///
/// `HIQLITE_MAX_INFLIGHT_APPENDS` overrides the window for measurements. `1` is a legitimate value
/// and runs the stream one request at a time, so the override is only clamped away from `0`, which
/// sends no request at all: `AppendSession` would only ever poll answers, block on a stream that gets
/// none, and replication to that peer would stop without a log line and without an error. An override
/// that is not a number stops the node at startup, like the other environment reads of this crate.
#[cfg(not(feature = "sequential-raft-network"))]
static MAX_INFLIGHT_APPENDS: LazyLock<usize> =
    LazyLock::new(|| match std::env::var("HIQLITE_MAX_INFLIGHT_APPENDS") {
        Ok(value) => value
            .parse::<usize>()
            .expect("HIQLITE_MAX_INFLIGHT_APPENDS must be a number")
            .max(1),
        Err(_) => DEFAULT_INFLIGHT_APPENDS,
    });

/// The reorder buffer of one connection.
///
/// The socket answers a connection in the order it received its requests, and openraft wants the
/// answers of a replication stream in that same order. A hash map on the request id is keyed by
/// exactly what an answer names, and ids are integers, so the hash is a multiply and a shift.
///
/// Keeping the ids makes that order an assumption and not a requirement: an answer naming a later
/// request waits until the request the connection expects next is answered, and everything that
/// queued up behind it is delivered with it.
struct InFlight {
    /// The id of the oldest request that is not delivered yet.
    expected: usize,
    /// Sent, not answered.
    targets: rustc_hash::FxHashMap<usize, AckTarget>,
    /// Answered, not delivered.
    ready: rustc_hash::FxHashMap<usize, RaftStreamResponsePayload>,
    /// The request kind of every id in here as its `u8` code, so a stall can name what it waits
    /// for without keeping a name per request.
    kinds: rustc_hash::FxHashMap<usize, u8>,
}

impl InFlight {
    /// A reorder map with the buffer's starting capacity, keyed by the request id.
    fn map<V>() -> rustc_hash::FxHashMap<usize, V> {
        rustc_hash::FxHashMap::with_capacity_and_hasher(
            INFLIGHT_CAPACITY,
            rustc_hash::FxBuildHasher,
        )
    }

    fn new() -> Self {
        Self {
            expected: 0,
            targets: Self::map(),
            ready: Self::map(),
            kinds: Self::map(),
        }
    }

    /// Register a request that goes onto the socket. The id is the connection's own send counter, so
    /// a queue that has just emptied starts expecting this one.
    #[inline]
    fn push(&mut self, id: usize, target: AckTarget, kind: RequestKind) {
        if self.targets.is_empty() {
            self.expected = id;
        }
        self.targets.insert(id, target);
        self.kinds.insert(id, kind as u8);
    }

    /// Deliver one answer, together with everything that had queued up behind it. `false` for an id
    /// the connection never sent: that answer belongs to no caller, and delivering it would
    /// acknowledge a request nobody is waiting for.
    #[inline]
    fn answer(&mut self, id: usize, payload: RaftStreamResponsePayload) -> bool {
        if !self.targets.contains_key(&id) {
            return false;
        }
        self.ready.insert(id, payload);

        while let Some(payload) = self.ready.remove(&self.expected) {
            let id = self.expected;
            let target = self
                .targets
                .remove(&id)
                .expect("an answer in the reorder buffer always has the target it was sent with");
            let kind = self.kinds.remove(&id).and_then(RequestKind::from_code);
            self.expected += 1;
            if !target.deliver(payload) {
                // The peer did its job: the request is committed and answered. The caller that sent
                // it is gone, so the answer has nowhere to go, which is a caller-side timeout, not
                // a network fault, and it is worth a line that names the request.
                warn!(
                    "Raft stream answer for request {id} ({kind:?}) has no caller left: the peer committed it and the caller had given up"
                );
            }
        }

        true
    }

    /// Requests sent and not answered yet.
    fn len(&self) -> usize {
        self.targets.len()
    }

    fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Fail everything the connection sent on a socket that is gone. A response for those requests
    /// can never arrive on the next connection: the server answers every request on the connection
    /// it received it on.
    fn fail_all(&mut self, err: &str) {
        for (_, target) in std::mem::take(&mut self.targets) {
            target.fail(Error::Connect(err.into()));
        }
        self.ready.clear();
        self.kinds.clear();
    }
}

/// The wire pair of one Raft group's `AppendEntries` RPC: how to wrap the request for the socket,
/// and how to take the answer back out of a response payload.
///
/// The two travel together so the request type of one group can never be paired with the answer
/// type of the other.
#[cfg(any(feature = "cache", feature = "sqlite"))]
pub(crate) trait AppendWire: Copy + 'static {
    type Config: RaftTypeConfig<NodeId = NodeId>;

    /// Wraps an `AppendEntries` request and the place its answer goes back to into the message for
    /// the socket.
    fn request(ack: AckTarget, req: AppendEntriesRequest<Self::Config>) -> RaftRequest;

    /// Wraps the answer channel of a replication stream and the end of the log range of one of its
    /// requests.
    #[cfg(not(feature = "sequential-raft-network"))]
    fn stream_ack(
        sender: flume::Sender<StreamAnswer<Self::Config>>,
        last_log_id: Option<LogIdOf<Self::Config>>,
    ) -> AckTarget;

    /// Takes the `AppendEntries` answer out of a response payload, `None` for any other payload.
    fn response(payload: RaftStreamResponsePayload) -> Option<AppendAnswer<Self::Config>>;
}

#[cfg(feature = "sqlite")]
#[derive(Clone, Copy)]
pub(crate) struct AppendDb;

#[cfg(feature = "sqlite")]
impl AppendWire for AppendDb {
    type Config = TypeConfigSqlite;

    #[inline]
    fn request(ack: AckTarget, req: AppendEntriesRequest<Self::Config>) -> RaftRequest {
        RaftRequest::AppendDB((ack, req))
    }

    #[cfg(not(feature = "sequential-raft-network"))]
    #[inline]
    fn stream_ack(
        sender: flume::Sender<StreamAnswer<Self::Config>>,
        last_log_id: Option<LogIdOf<Self::Config>>,
    ) -> AckTarget {
        AckTarget::AppendDb(StreamAck {
            sender,
            last_log_id,
        })
    }

    #[inline]
    fn response(payload: RaftStreamResponsePayload) -> Option<AppendAnswer<Self::Config>> {
        match payload {
            RaftStreamResponsePayload::AppendDB(res) => {
                Some(res.map(Into::into).map_err(|err| err.0))
            }
            _ => None,
        }
    }
}

#[cfg(feature = "cache")]
#[derive(Clone, Copy)]
pub(crate) struct AppendCache;

#[cfg(feature = "cache")]
impl AppendWire for AppendCache {
    type Config = TypeConfigCache;

    #[inline]
    fn request(ack: AckTarget, req: AppendEntriesRequest<Self::Config>) -> RaftRequest {
        RaftRequest::AppendCache((ack, req))
    }

    #[cfg(not(feature = "sequential-raft-network"))]
    #[inline]
    fn stream_ack(
        sender: flume::Sender<StreamAnswer<Self::Config>>,
        last_log_id: Option<LogIdOf<Self::Config>>,
    ) -> AckTarget {
        AckTarget::AppendCache(StreamAck {
            sender,
            last_log_id,
        })
    }

    #[inline]
    fn response(payload: RaftStreamResponsePayload) -> Option<AppendAnswer<Self::Config>> {
        match payload {
            RaftStreamResponsePayload::AppendCache(res) => {
                Some(res.map(Into::into).map_err(|err| err.0))
            }
            _ => None,
        }
    }
}

/// The size a Raft request may reach before the transport warns about it, in bytes.
///
/// openraft bounds a replication request by the number of entries it packs, never by their size, so
/// a request is as big as the entries the leader had queued: a transaction is a single entry of
/// whatever size the application gives it. A request of this size travels the network as one
/// message, the follower collects and decodes it as one message, and everything else that connection
/// carries queues up behind it. Measured on a three-node cluster on one machine: 28 MB replicates
/// fine, 57 MB stalls its connection until the write times out, and the budget is a quarter of that
/// stable value because the limit depends on the machine and the network. Splitting a request is the
/// application's call, so this is the loud marker that one got away too big.
pub(crate) const WARN_REQUEST_BYTES: usize = 8 * 1024 * 1024;

/// The wire's snapshot message builder, so the chunk helper stays generic over both groups.
type SnapshotRequestFn = fn(
    (
        oneshot::Sender<Result<RaftStreamResponsePayload, Error>>,
        SnapshotWireRequest,
    ),
) -> RaftRequest;

/// The shape of one append answer, for the counters only.
pub struct NetworkStreaming {
    pub node_id: NodeId,
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
    pub secret_raft: Vec<u8>,
    pub raft_type: RaftType,
    pub heartbeat_interval: u64,
    pub is_raft_stopped: Arc<AtomicBool>,
    pub is_startup_finished: Arc<AtomicBool>,
}

#[cfg(feature = "cache")]
impl RaftNetworkFactory<TypeConfigCache> for NetworkStreaming {
    type Network = NetworkConnectionStreaming;

    #[tracing::instrument(level = "debug", skip_all)]
    async fn new_client(&mut self, _target: NodeId, node: &Node) -> Self::Network {
        debug!("Building new Raft Cache client with target {}", node);
        Self::log_stream_mode(&self.raft_type, node);

        // Unbounded on purpose: `Drop` signals shutdown with a `try_send`, which must never fail.
        // How deep this queue is allowed to get is the transport's own bound, not the channel's.
        let (sender, rx) = flume::unbounded();

        let task = tokio::task::spawn(Box::pin(Self::ws_handler(
            self.node_id,
            self.raft_type.clone(),
            node.clone(),
            self.tls_config.clone(),
            self.secret_raft.clone(),
            rx,
            self.heartbeat_interval,
            self.is_raft_stopped.clone(),
            self.is_startup_finished.clone(),
        )));

        NetworkConnectionStreaming {
            node: node.clone(),
            sender,
            task: Some(task),
        }
    }

    /// openraft's heartbeat worker gets a socket of its own, and one task on it.
    ///
    /// A heartbeat is a single entry-less append and its answer, on a socket that carries nothing
    /// else, so this path has no queue, no window of unanswered appends and no reorder buffer: it
    /// writes the request and reads the answer inline. The worker is how a leader renews its lease,
    /// and a heartbeat that times out is the leader reading a healthy peer as one it cannot reach.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn new_heartbeat_client(&mut self, _target: NodeId, node: &Node) -> Self::Network {
        debug!("Building new Raft Cache heartbeat socket with target {node:?}");
        // Unbounded for the same reason as the data connection: `Drop` signals shutdown with a
        // `try_send`, which must never fail.
        let (sender, rx) = flume::unbounded();
        let task = tokio::task::spawn(Box::pin(Self::ws_handler_heartbeat(
            self.node_id,
            self.raft_type.clone(),
            node.clone(),
            self.tls_config.clone(),
            self.secret_raft.clone(),
            rx,
            self.heartbeat_interval,
            self.is_raft_stopped.clone(),
        )));

        NetworkConnectionStreaming {
            node: node.clone(),
            sender,
            task: Some(task),
        }
    }
}

#[cfg(feature = "sqlite")]
impl RaftNetworkFactory<TypeConfigSqlite> for NetworkStreaming {
    type Network = NetworkConnectionStreaming;

    #[tracing::instrument(level = "debug", skip_all)]
    async fn new_client(&mut self, _target: NodeId, node: &Node) -> Self::Network {
        debug!("Building new Raft DB client with target {}", node);
        Self::log_stream_mode(&self.raft_type, node);

        // Unbounded for the same reason as the Cache group above.
        let (sender, rx) = flume::unbounded();

        let task = tokio::task::spawn(Box::pin(Self::ws_handler(
            self.node_id,
            self.raft_type.clone(),
            node.clone(),
            self.tls_config.clone(),
            self.secret_raft.clone(),
            rx,
            self.heartbeat_interval,
            self.is_raft_stopped.clone(),
            self.is_startup_finished.clone(),
        )));

        NetworkConnectionStreaming {
            node: node.clone(),
            sender,
            task: Some(task),
        }
    }

    /// The Cache group's heartbeat socket above, for the DB group.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn new_heartbeat_client(&mut self, _target: NodeId, node: &Node) -> Self::Network {
        debug!("Building new Raft DB heartbeat socket with target {node:?}");
        // Unbounded for the same reason as the data connection: `Drop` signals shutdown with a
        // `try_send`, which must never fail.
        let (sender, rx) = flume::unbounded();
        let task = tokio::task::spawn(Box::pin(Self::ws_handler_heartbeat(
            self.node_id,
            self.raft_type.clone(),
            node.clone(),
            self.tls_config.clone(),
            self.secret_raft.clone(),
            rx,
            self.heartbeat_interval,
            self.is_raft_stopped.clone(),
        )));

        NetworkConnectionStreaming {
            node: node.clone(),
            sender,
            task: Some(task),
        }
    }
}

#[derive(Debug)]
pub(crate) enum RaftRequest {
    #[cfg(feature = "sqlite")]
    AppendDB((AckTarget, AppendEntriesRequest<TypeConfigSqlite>)),
    #[cfg(feature = "sqlite")]
    VoteDB(
        (
            oneshot::Sender<Result<RaftStreamResponsePayload, Error>>,
            VoteRequest<TypeConfigSqlite>,
        ),
    ),
    #[cfg(feature = "sqlite")]
    SnapshotDB(
        (
            oneshot::Sender<Result<RaftStreamResponsePayload, Error>>,
            SnapshotWireRequest,
        ),
    ),
    #[cfg(feature = "sqlite")]
    TransferLeaderDB(
        (
            oneshot::Sender<Result<RaftStreamResponsePayload, Error>>,
            TransferLeaderRequest<TypeConfigSqlite>,
        ),
    ),

    #[cfg(feature = "cache")]
    AppendCache((AckTarget, AppendEntriesRequest<TypeConfigCache>)),
    #[cfg(feature = "cache")]
    VoteCache(
        (
            oneshot::Sender<Result<RaftStreamResponsePayload, Error>>,
            VoteRequest<TypeConfigCache>,
        ),
    ),
    #[cfg(feature = "cache")]
    SnapshotCache(
        (
            oneshot::Sender<Result<RaftStreamResponsePayload, Error>>,
            SnapshotWireRequest,
        ),
    ),
    #[cfg(feature = "cache")]
    TransferLeaderCache(
        (
            oneshot::Sender<Result<RaftStreamResponsePayload, Error>>,
            TransferLeaderRequest<TypeConfigCache>,
        ),
    ),

    StreamResponse(RaftStreamResponse),

    ReaderExit,
    /// A caller gave up on an answer: drop the connection and open a new one. The reorder buffer
    /// delivers in send order, so a lost answer holds back every later one on that connection.
    Reconnect,
    Shutdown,
}

#[derive(Debug)]
enum WritePayload {
    /// Serialized [`WireEnvelope`] for the socket, with the id of the request it carries. The id is
    /// what the pieces of an oversized message are tagged with.
    Payload(usize, Vec<u8>),
    Close,
}

/// A [`JoinHandle`] that aborts its task when dropped.
///
/// `ws_handler` owns the handles of the reader and writer tasks that hold the
/// two halves of the WebSocket, and aborts them on its own reconnect path. That
/// path never runs when `ws_handler` is itself aborted, and dropping a bare
/// `JoinHandle` only detaches its task instead of cancelling it, so the two
/// tasks would keep the socket open for good. Wrapping the handles propagates
/// the cancellation: aborting `ws_handler` drops its locals, and dropping this
/// guard aborts the task it holds.
struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    /// Abort eagerly. Idempotent, so the explicit aborts on the reconnect path
    /// and the later `Drop` do not conflict.
    #[inline]
    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[allow(clippy::type_complexity)]
impl NetworkStreaming {
    /// The transport this build compiles in, logged when a connection to a peer opens, so a run
    /// says out loud which networking it exercised.
    fn log_stream_mode(raft_type: &RaftType, node: &Node) {
        let mode = if cfg!(not(feature = "sequential-raft-network")) {
            "pipelined"
        } else {
            "sequential"
        };
        debug!(
            "Raft {} transport to node {}: {} stream_append",
            raft_type.as_str(),
            node.id,
            mode
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn ws_handler(
        this_node: NodeId,
        raft_type: RaftType,
        node: Node,
        tls_config: Option<Arc<rustls::ClientConfig>>,
        secret: Vec<u8>,
        rx: flume::Receiver<RaftRequest>,
        heartbeat_interval: u64,
        is_raft_stopped: Arc<AtomicBool>,
        is_startup_finished: Arc<AtomicBool>,
    ) {
        let mut request_id = 0usize;
        let heartbeat_interval = heartbeat_interval.max(MIN_HEARTBEAT_INTERVAL_MS);
        let mut failed_retries: u32 = 0;
        // Every request this socket has sent and not answered yet, keyed by the id the server echoes
        // back in its answer. Everything in it is failed on the reconnect path, so it is empty again
        // before a new connection starts.
        let mut in_flight = InFlight::new();
        let mut shutdown = false;

        'outer: loop {
            if is_raft_stopped.load(Ordering::Relaxed) {
                if !is_startup_finished.load(Ordering::Relaxed) {
                    debug!("Raft is still starting up - skipping initial connection");
                    time::sleep(Duration::from_secs(1)).await;
                    continue;
                }

                debug!("Raft is stopped - exiting NetworkStreaming::ws_handler()");
                break;
            }

            debug!(
                "Trying to open Raft {} stream to node {}",
                raft_type.as_str(),
                node.id
            );
            let socket = {
                match web_socket_connect::try_connect(
                    this_node,
                    &node.addr_raft,
                    &format!("/stream/{}", raft_type.as_str()),
                    tls_config.clone(),
                    &secret,
                )
                .await
                {
                    Ok(socket) => {
                        failed_retries = 0;
                        info!(
                            "Raft {} stream to node {} is open",
                            raft_type.as_str(),
                            node.id
                        );
                        Self::log_stream_mode(&raft_type, &node);
                        socket
                    }
                    Err(err) => {
                        // Back off after RECONNECT_FAST_RETRIES consecutive fast attempts so a
                        // restarting node does not spam the log, while a reconnect stays responsive.
                        let interval = if failed_retries < RECONNECT_FAST_RETRIES {
                            heartbeat_interval
                        } else {
                            RECONNECT_SLOW_INTERVAL_MS.max(heartbeat_interval)
                        };
                        failed_retries += 1;

                        error!(
                            "Raft {} socket to node {} is not reachable: {} - next attempt in {}ms",
                            raft_type.as_str(),
                            node.id,
                            err,
                            interval
                        );

                        // if there is a network error, no reason to try too hard to connect
                        time::sleep(Duration::from_millis(interval)).await;

                        // Nothing reaches the socket while we are not connected, so every queued
                        // request has to be failed here. A pipelined stream queues its whole payload
                        // at once, and the channel is unbounded, so this has to drain fully rather
                        // than take a fixed number of items.
                        if Self::drain_requests(&rx, "the peer was not reachable") {
                            break 'outer;
                        }

                        continue;
                    }
                }
            };
            debug_assert!(
                in_flight.is_empty(),
                "raft in flight buffer should always be empty when restoring a connection: {}",
                in_flight.len()
            );

            // The relay loop below is the single point both directions run through, and a pipelined
            // stream hands it a whole payload at once. A capacity of 1 would make the relay wait for
            // the socket writer before it routes the next request, and an answer arriving behind
            // that wait would stall the stream that is waiting for it, so both carry the full
            // pipeline. Their size is bounded by openraft's own replication buffers, not by here.
            let (tx_write, rx_write) = flume::unbounded();
            let (tx_read, rx_read) = flume::unbounded();

            // TODO splitting needs `unstable-split` feature right now but is about to be stabilized soon
            let (read, write) = socket.split(tokio::io::split);
            // IMPORTANT: the reader is NOT CANCEL SAFE in v0.8!
            let read = FragmentCollectorRead::new(read);

            // Guarded: `ws_handler` may be aborted before it reaches the
            // aborts below, and these must then cancel and not detach.
            let handle_read =
                AbortOnDrop(task::spawn(Box::pin(Self::stream_reader(read, tx_read))));
            let handle_write =
                AbortOnDrop(task::spawn(Box::pin(Self::stream_writer(write, rx_write))));

            // Frames the previous connection's reader had already queued belong to requests that
            // path failed when it broke the connection. Drop them rather than matching them
            // against this connection's ids.
            // TODO this should not be necessary? We just created this channel, and the socket was closed anyway.
            while let Ok(req) = rx_read.try_recv() {
                debug!("Dropping a frame of the previous raft connection: {req:?}");
            }

            loop {
                let res = select! {

                    res = rx_read.recv_async() => res,
                    res = rx.recv_async() => res,
                };
                let req = match res {
                    Ok(r) => r,
                    Err(err) => {
                        warn!("Client stream reader error: {}", err,);
                        if rx.is_disconnected() {
                            debug!("Raft tx dropped - exiting Stream Reader");
                            shutdown = true;
                        }
                        if rx_read.is_disconnected() {
                            debug!("Client Stream reader exited - initiating shutdown + reconnect");
                        }
                        break;
                    }
                };

                let stream_req = match req {
                    #[cfg(feature = "sqlite")]
                    RaftRequest::AppendDB((target, req)) => Some((
                        target,
                        RaftStreamRequest::AppendDB((request_id, req.into())),
                    )),
                    #[cfg(feature = "sqlite")]
                    RaftRequest::VoteDB((ack, req)) => Some((
                        AckTarget::Call(ack),
                        RaftStreamRequest::VoteDB((request_id, req.into())),
                    )),
                    #[cfg(feature = "sqlite")]
                    RaftRequest::SnapshotDB((ack, mut req)) => {
                        req.request_id = request_id;
                        Some((AckTarget::Call(ack), RaftStreamRequest::SnapshotDB(req)))
                    }
                    #[cfg(feature = "sqlite")]
                    RaftRequest::TransferLeaderDB((ack, req)) => Some((
                        AckTarget::Call(ack),
                        RaftStreamRequest::TransferLeaderDB((request_id, req.into())),
                    )),

                    #[cfg(feature = "cache")]
                    RaftRequest::AppendCache((target, req)) => Some((
                        target,
                        RaftStreamRequest::AppendCache((request_id, req.into())),
                    )),
                    #[cfg(feature = "cache")]
                    RaftRequest::VoteCache((ack, req)) => Some((
                        AckTarget::Call(ack),
                        RaftStreamRequest::VoteCache((request_id, req.into())),
                    )),
                    #[cfg(feature = "cache")]
                    RaftRequest::SnapshotCache((ack, mut req)) => {
                        req.request_id = request_id;
                        Some((AckTarget::Call(ack), RaftStreamRequest::SnapshotCache(req)))
                    }
                    #[cfg(feature = "cache")]
                    RaftRequest::TransferLeaderCache((ack, req)) => Some((
                        AckTarget::Call(ack),
                        RaftStreamRequest::TransferLeaderCache((request_id, req.into())),
                    )),

                    RaftRequest::StreamResponse(resp) => {
                        // The server echoes the id of the request it answered. Delivering in send
                        // order is the reorder buffer's job, and an id the connection never sent
                        // acknowledges a request nobody is waiting for.
                        if !in_flight.answer(resp.request_id, resp.payload) {
                            error!(
                                "client ack for RaftStreamResponse missing: {}",
                                resp.request_id
                            );
                        }
                        None
                    }

                    RaftRequest::ReaderExit => {
                        debug!(
                            "ReaderExit - Client Stream reader exited - initiating shutdown + reconnect"
                        );
                        break;
                    }
                    RaftRequest::Reconnect => {
                        warn!(
                            "Raft {} stream to node {} left a request unanswered - reconnecting",
                            raft_type.as_str(),
                            node.id
                        );
                        break;
                    }
                    RaftRequest::Shutdown => {
                        debug!("RaftRequest::Shutdown");
                        shutdown = true;
                        break;
                    }
                };

                if let Some((target, payload)) = stream_req {
                    let kind = payload.kind();

                    let bytes = serialize(&WireEnvelope::Message(payload))
                        .expect("a Raft request must serialize");
                    if let Err(err) = tx_write
                        .send_async(WritePayload::Payload(request_id, bytes))
                        .await
                    {
                        target.fail(Error::Connect(format!(
                            "Error sending Write Request to WebSocket writer: {err}"
                        )));
                        break;
                    }

                    in_flight.push(request_id, target, kind);
                    request_id += 1;
                }
            }

            let _ = tx_write.send_async(WritePayload::Close).await;

            // A response for a request sent on the dead socket can never arrive on the next one:
            // the server answers every request on the connection it received it on.
            in_flight.fail_all("Raft WebSocket stream ended");

            // Give the writer enough time to possibly send out the close request.
            // Since we need to re-connect, there is no need to rush anyway.
            time::sleep(Duration::from_millis(250)).await;

            handle_write.abort();
            handle_read.abort();

            if shutdown {
                break;
            }
        }

        // The channel keeps what is queued in it for as long as a sender is alive, so a request that
        // is still in there would leave its caller waiting for an answer that never comes.
        Self::drain_requests(&rx, "the Raft client has shut down");

        debug!("Raft Client shut down, tx closed, exiting WsHandler");
    }

    /// The socket of a peer's heartbeat worker: one task, one request at a time, answered inline.
    ///
    /// `Trigger::heartbeat()` reaches openraft's heartbeat worker, and the worker sends its ack
    /// request over this socket, so the requests here are appends without entries. The task writes
    /// one, reads its answer, and hands it to the caller that waits on it, which is the whole
    /// protocol: no queue, no window of unanswered appends, no reorder buffer, no chunk split, the
    /// payloads of this socket are small by construction.
    #[allow(clippy::too_many_arguments)]
    async fn ws_handler_heartbeat(
        this_node: NodeId,
        raft_type: RaftType,
        node: Node,
        tls_config: Option<Arc<rustls::ClientConfig>>,
        secret: Vec<u8>,
        rx: flume::Receiver<RaftRequest>,
        heartbeat_interval: u64,
        is_raft_stopped: Arc<AtomicBool>,
    ) {
        let path = format!("/stream/{}/heartbeat", raft_type.as_str());
        let heartbeat_interval = heartbeat_interval.max(MIN_HEARTBEAT_INTERVAL_MS);
        let mut failed_retries: u32 = 0;
        let mut request_id = 0usize;

        'outer: loop {
            // Nothing can leave before the next socket is open, and openraft gives up on a
            // heartbeat at its own interval, so whatever queued up during an outage is stale by the
            // time there is a connection again. Sending it then answers requests nobody waits for.
            if Self::drain_requests(&rx, "no heartbeat socket was open for these") {
                break 'outer;
            }

            // A node starts stopped, and its endpoints reject a socket until startup is finished, so
            // a stopped node has to keep polling this flag rather than leave on its first read.
            if is_raft_stopped.load(Ordering::Relaxed) {
                time::sleep(Duration::from_secs(1)).await;
                continue;
            }

            let Ok(mut socket) = web_socket_connect::try_connect(
                this_node,
                &node.addr_raft,
                &path,
                tls_config.clone(),
                &secret,
            )
            .await
            else {
                // Back off after RECONNECT_FAST_RETRIES consecutive fast attempts, like the
                // replication socket and the client stream above.
                let interval = if failed_retries < RECONNECT_FAST_RETRIES {
                    heartbeat_interval
                } else {
                    RECONNECT_SLOW_INTERVAL_MS.max(heartbeat_interval)
                };
                failed_retries += 1;

                debug!(
                    "Raft heartbeat socket to node {} is not open yet - next attempt in {}ms",
                    node.id, interval
                );
                time::sleep(Duration::from_millis(interval)).await;
                continue;
            };
            // reset on successful connect
            failed_retries = 0;

            debug!("Raft heartbeat socket to node {} is open", node.id);
            let read_timeout = Duration::from_millis(heartbeat_interval);

            loop {
                let Ok(req) = rx.recv_async().await else {
                    break 'outer;
                };

                let (target, payload) = match req {
                    #[cfg(feature = "sqlite")]
                    RaftRequest::AppendDB((target, req)) => (
                        target,
                        RaftStreamRequest::AppendDB((request_id, req.into())),
                    ),
                    #[cfg(feature = "cache")]
                    RaftRequest::AppendCache((target, req)) => (
                        target,
                        RaftStreamRequest::AppendCache((request_id, req.into())),
                    ),

                    RaftRequest::Shutdown => break 'outer,

                    req => {
                        warn!(
                            "Raft heartbeat socket got a request that is not a heartbeat: {req:?}"
                        );
                        Self::fail_request(req, "the heartbeat socket carries heartbeats only");
                        continue;
                    }
                };

                let id = request_id;
                request_id += 1;

                let write = socket.write_frame(Frame::binary(Payload::from(
                    serialize(&WireEnvelope::Message(payload))
                        .expect("a Raft heartbeat must serialize"),
                )));
                if write.await.is_err() {
                    target.fail(Error::Connect(
                        "the peer stopped reading the heartbeat".into(),
                    ));
                    break;
                }

                // openraft gives up on a heartbeat at its own interval, so waiting far past that
                // only keeps this socket busy while the leader already moved on. The floor keeps a
                // zero interval, which openraft accepts, from turning this into a spin loop.
                let read = time::timeout(read_timeout, socket.read_frame()).await;
                let Ok(Ok(frame)) = read else {
                    target.fail(Error::Connect(
                        "the peer did not answer the heartbeat in time".into(),
                    ));
                    break;
                };

                // The answer of the request just sent, on a socket that carries one at a time.
                let mut chunks = ChunkAssembler::new();
                let answer = match Self::decode_answer(&mut chunks, &frame) {
                    Ok(Some(answer)) => answer,
                    Ok(None) => {
                        target.fail(Error::Connect(
                            "the peer answered the heartbeat with nothing".into(),
                        ));
                        break;
                    }
                    Err(_) => {
                        target.fail(Error::Connect(
                            "the peer answered the heartbeat with a broken payload".into(),
                        ));
                        break;
                    }
                };
                if answer.request_id != id {
                    target.fail(Error::Connect(format!(
                        "the peer answered heartbeat request {id} with {}",
                        answer.request_id
                    )));
                    continue;
                }
                target.deliver(answer.payload);
            }

            warn!("Raft heartbeat socket to node {} is gone", node.id);
            time::sleep(Duration::from_millis(heartbeat_interval)).await;
        }
    }

    /// Fails every request queued on a socket that cannot send it, and reports a shutdown request.
    ///
    /// openraft stops waiting for a request at its own interval, so a queue built up during an
    /// outage, or during a connect that takes its time, holds callers that stopped waiting long ago.
    /// Each of them gets its transport error here instead of a burst of stale requests after the
    /// reconnect, and the fresh socket carries only what was asked for after it opened.
    fn drain_requests(rx: &flume::Receiver<RaftRequest>, msg: &str) -> bool {
        let mut dropped = 0usize;
        let mut shutdown = false;
        while let Ok(req) = rx.try_recv() {
            match req {
                RaftRequest::Shutdown => shutdown = true,
                req => {
                    dropped += 1;
                    Self::fail_request(req, msg);
                }
            }
        }
        if dropped > 0 {
            debug!("failed {dropped} raft requests: {msg}");
        }
        shutdown
    }

    /// The caller of a request a socket cannot deliver.
    fn fail_request(req: RaftRequest, msg: &str) {
        let target = match req {
            #[cfg(feature = "sqlite")]
            RaftRequest::AppendDB((target, _)) => Some(target),
            #[cfg(feature = "sqlite")]
            RaftRequest::VoteDB((ack, _))
            | RaftRequest::SnapshotDB((ack, _))
            | RaftRequest::TransferLeaderDB((ack, _)) => Some(AckTarget::Call(ack)),

            #[cfg(feature = "cache")]
            RaftRequest::AppendCache((target, _)) => Some(target),
            #[cfg(feature = "cache")]
            RaftRequest::VoteCache((ack, _))
            | RaftRequest::SnapshotCache((ack, _))
            | RaftRequest::TransferLeaderCache((ack, _)) => Some(AckTarget::Call(ack)),

            RaftRequest::StreamResponse(_) | RaftRequest::ReaderExit | RaftRequest::Reconnect => {
                None
            }
            RaftRequest::Shutdown => None,
        };

        if let Some(target) = target {
            target.fail(Error::Connect(msg.to_string()));
        }
    }

    /// One response frame of a peer into its answer, chunks assembled.
    ///
    /// `Ok(None)` when the frame carries no answer: a control frame, or a chunk still missing its
    /// pieces. `Err` is a payload that does not decode, and the caller has to drop that connection:
    /// the reorder buffer delivers strictly by request id, so one answer that is thrown away leaves
    /// every later answer of that connection waiting inside it, and nothing would reconnect.
    fn decode_answer(
        chunks: &mut ChunkAssembler,
        frame: &Frame,
    ) -> Result<Option<RaftStreamResponse>, Error> {
        match frame.opcode {
            OpCode::Continuation | OpCode::Text | OpCode::Ping | OpCode::Pong | OpCode::Close => {
                Ok(None)
            }
            OpCode::Binary => {
                let bytes = &*frame.payload;
                match deserialize::<WireEnvelope<RaftStreamResponse>>(bytes) {
                    Ok(WireEnvelope::Message(payload)) => Ok(Some(payload)),
                    // A peer sends a big response in pieces, and only the assembled one goes on
                    // to openraft.
                    Ok(WireEnvelope::Chunk(chunk)) => {
                        let Some(bytes) = chunks.take(&chunk) else {
                            return Ok(None);
                        };
                        match deserialize::<WireEnvelope<RaftStreamResponse>>(&bytes) {
                            Ok(WireEnvelope::Message(payload)) => Ok(Some(payload)),
                            Ok(WireEnvelope::Chunk(_)) => {
                                error!(
                                    "A reassembled response for group {} carries chunks again, {} bytes",
                                    chunk.group,
                                    bytes.len()
                                );
                                Err(Error::Connect(
                                    "a reassembled raft response carries chunks again".into(),
                                ))
                            }
                            Err(err) => {
                                error!("Error deserializing a reassembled response: {err:?}");
                                Err(Error::Bincode(err.to_string()))
                            }
                        }
                    }
                    Err(err) => {
                        // corrupt frame from a cluster member: drop the connection instead of
                        // panicking the raft client task
                        error!("Error deserializing raft response from member: {err:?}");
                        Err(Error::Bincode(err.to_string()))
                    }
                }
            }
        }
    }

    async fn stream_reader(
        mut read: FragmentCollectorRead<ReadHalf<TokioIo<Upgraded>>>,
        tx: flume::Sender<RaftRequest>,
    ) {
        // A peer sends a response that is bigger than one chunk in pieces, which are assembled here.
        let mut chunks = ChunkAssembler::new();

        loop {
            let frame = match read
                .read_frame(&mut |frame| async move {
                    debug!(
                        "Received obligated send in stream client: OpCode: {:?}: {:?}",
                        frame.opcode.clone(),
                        frame.payload
                    );
                    Ok::<(), Error>(())
                })
                .await
            {
                Ok(frame) => frame,
                // The same silent exit as on the server side: a read error used to end the reader
                // with no log, so a refused oversized message left nothing behind.
                Err(err) => {
                    error!("Raft client stream read error: {err:?} - the reader stops");
                    break;
                }
            };
            match Self::decode_answer(&mut chunks, &frame) {
                Ok(Some(payload)) => {
                    if let Err(err) = tx.send_async(RaftRequest::StreamResponse(payload)).await {
                        error!(
                            "Error sending Response to Raft client stream manager: {:?}",
                            err
                        );
                    }
                }
                Ok(None) => {
                    if frame.opcode == OpCode::Close {
                        break;
                    }
                }
                // One answer is lost for good, and the reorder buffer hands out strictly in send
                // order, so every answer behind it would wait inside it on a connection that nobody
                // reconnects. Ending the reader is what makes the client task reconnect.
                Err(_) => {
                    error!("Raft client stream reader drops the connection after a bad response");
                    break;
                }
            }
        }

        let _ = tx.send_async(RaftRequest::ReaderExit).await;
        debug!("Exiting Client Stream Reader");
    }

    async fn stream_writer(
        mut write: WebSocketWrite<WriteHalf<TokioIo<Upgraded>>>,
        rx: flume::Receiver<WritePayload>,
    ) {
        let mut queue = WriteQueue::new(&rx);

        while let Some(payload) = queue.next().await {
            match payload {
                WritePayload::Payload(id, bytes) => {
                    // The writer is the one place that holds the finished wire bytes of a request,
                    // and this task has nothing else to do with them, so the size is looked at here
                    // and not on the task that produced them. Over one chunk of payload the message
                    // goes out in pieces, which the peer reassembles before it hands the request to
                    // openraft. A single frame of a few hundred MB is refused by the WebSocket
                    // reader outright.
                    let len = bytes.len();
                    let chunks = len.div_ceil(WIRE_CHUNK_BYTES);
                    if len > WARN_REQUEST_BYTES {
                        warn!(
                            r"
    Raft request {id} is {len} bytes on the wire, over the {WARN_REQUEST_BYTES} byte budget: it
    travels as {chunks} chunks, the follower collects them into a single message before openraft
    sees it, and everything else on this connection queues up behind it. Split the payload in the
    application. This may work, but it can trigger Raft issues on slower networks.
                            "
                        );
                    } else if chunks > 1 {
                        warn!("Raft request {id} is {len} bytes, sending it as {chunks} chunks");
                    }

                    let mut broken = false;
                    if chunks == 1 {
                        if write
                            .write_frame(Frame::binary(Payload::from(bytes)))
                            .await
                            .is_err()
                        {
                            broken = true;
                        }
                    } else {
                        for (seq, data) in bytes.chunks(WIRE_CHUNK_BYTES).enumerate() {
                            let env = WireEnvelope::<RaftStreamRequest>::Chunk(WireChunk {
                                group: id,
                                seq: seq as u32,
                                last: seq + 1 == chunks,
                                data: data.to_vec(),
                            });
                            let frame = Frame::binary(Payload::from(
                                serialize(&env).expect("a Raft request chunk must serialize"),
                            ));
                            if write.write_frame(frame).await.is_err() {
                                broken = true;
                                break;
                            }
                        }
                    }
                    if broken {
                        error!("Client Stream error: the peer stopped reading");
                        break;
                    }
                }
                WritePayload::Close => {
                    debug!("Received Close request in Client Stream Writer");
                    let _ = write.write_frame(Frame::close(1000, b"go away")).await;
                    break;
                }
            }
        }

        debug!("Exiting Client Stream Writer");
    }
}

#[allow(clippy::type_complexity)]
pub struct NetworkConnectionStreaming {
    node: Node,
    sender: flume::Sender<RaftRequest>,
    task: Option<JoinHandle<()>>,
}

impl Drop for NetworkConnectionStreaming {
    fn drop(&mut self) {
        // The request channel is unbounded, so this never fails on a full queue.
        let _ = self.sender.try_send(RaftRequest::Shutdown);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl NetworkConnectionStreaming {
    #[inline]
    async fn send(
        &mut self,
        req: RaftRequest,
        rx: oneshot::Receiver<Result<RaftStreamResponsePayload, Error>>,
    ) -> Result<RaftStreamResponsePayload, Error> {
        tracing::debug!(
            req = debug(&req),
            "sending rpc request to {}",
            self.node.addr_raft
        );

        self.sender.send_async(req).await.map_err(|err| {
            error!(
                "NetworkConnectionStreaming::send to node {}: {}",
                self.node.id,
                err.to_string()
            );
            Error::Connect(err.to_string())
        })?;

        rx.await.map_err(|err| Error::Connect(err.to_string()))?
    }

    /// One `AppendEntries` round trip on the connection: the request onto the socket, then its
    /// answer. `append_entries` is exactly this.
    async fn append_entries_wire<W>(
        &mut self,
        req: AppendEntriesRequest<W::Config>,
    ) -> Result<AppendResult<W::Config>, RPCError<W::Config>>
    where
        W: AppendWire,
    {
        let (ack, rx) = oneshot::channel();
        let payload = self
            .send(W::request(AckTarget::Call(ack), req), rx)
            .await
            .map_err(|err| RPCError::Unreachable(Unreachable::new(&err)))?;

        match W::response(payload) {
            Some(res) => res.map_err(|err| RPCError::Unreachable(Unreachable::new(&err))),
            None => Err(RPCError::Unreachable(Unreachable::from_string(
                "Raft append answer carries a different payload type",
            ))),
        }
    }

    /// openraft's request stream, pipelined onto the connection.
    ///
    /// Every request openraft produces goes onto the socket the next time the answer stream is
    /// polled, and the answers of the session come back on their own channel in request order, each
    /// carrying the log range of the request it answers.
    ///
    /// The session never has more than `MAX_INFLIGHT_APPENDS` data appends on the socket at once:
    /// when the window is full it takes answers only, which is the backpressure openraft leaves to
    /// the transport, and an append that arrives with the window full waits for a slot. The requests
    /// of a session keep their send order, which is what openraft takes back from a stream.
    #[cfg(not(feature = "sequential-raft-network"))]
    fn append_stream<'s, S, W>(&self, input: S) -> BoxFuture<'s, OpenAppendStream<'s, W::Config>>
    where
        S: Stream<Item = AppendEntriesRequest<W::Config>> + OptionalSend + Unpin + 'static,
        W: AppendWire,
    {
        let (tx, rx) = flume::unbounded();
        let state = AppendSession {
            input: Some(input),
            sender: self.sender.clone(),
            answers: SessionAnswers(rx),
            open: Some(tx),
            inflight: 0,
            done: false,
        };

        Box::pin(async move {
            Ok(Box::pin(stream::unfold(state, |mut state| async move {
                if state.done {
                    return None;
                }

                loop {
                    // The window is checked before the request branch is built at all: a guard
                    // inside `select!` would discard the request openraft had already produced.
                    let outcome = if state.inflight >= *MAX_INFLIGHT_APPENDS {
                        let answer = state.answers.next().await;
                        AppendSession::answer::<W>(&mut state, answer)
                    } else {
                        select! {
                            biased;

                            answer = state.answers.next() => {
                                AppendSession::answer::<W>(&mut state, answer)
                            }

                            req = AppendSession::next_request(&mut state.input),
                                if state.input.is_some() =>
                            {
                                AppendSession::request::<W>(&mut state, req)
                            }
                        }
                    };

                    match outcome {
                        SessionOutcome::Poll => {}
                        SessionOutcome::Yield(res) => return Some((res, state)),
                        SessionOutcome::End => return None,
                    }
                }
            })) as AppendStream<'s, W::Config>)
        })
    }

    /// One answer of a replication stream as openraft wants it, and whether it acknowledges the
    /// whole request it answers.
    #[cfg(not(feature = "sequential-raft-network"))]
    fn stream_answer<W>(answer: StreamAnswer<W::Config>) -> StreamAnswerOf<W::Config>
    where
        W: AppendWire,
    {
        let StreamAnswer {
            payload,
            last_log_id,
        } = answer;

        let res = match payload {
            Err(err) => Err(RPCError::Unreachable(Unreachable::new(&err))),
            Ok(payload) => match W::response(payload) {
                Some(Ok(res)) => Ok(res),
                Some(Err(err)) => Err(RPCError::Unreachable(Unreachable::new(&err))),
                None => Err(RPCError::Unreachable(Unreachable::from_string(
                    "Raft append answer carries a different payload type",
                ))),
            },
        };

        // Only an acknowledgement of the whole request lets the stream go on. Everything behind the
        // answer that is not one is dropped: the leader rebuilds this replication from the point the
        // answer names.
        let fully_acked = matches!(&res, Ok(Ok(acked)) if *acked == last_log_id);
        (res, fully_acked)
    }
}

/// The answers of one replication session, in request order.
#[cfg(not(feature = "sequential-raft-network"))]
struct SessionAnswers<C: RaftTypeConfig>(flume::Receiver<StreamAnswer<C>>);

#[cfg(not(feature = "sequential-raft-network"))]
impl<C: RaftTypeConfig> SessionAnswers<C> {
    /// The next answer of the session. The borrow is of this field alone, which is what lets the
    /// answer stream poll for the next request and for the next answer in the same `select!`.
    async fn next(&mut self) -> Result<StreamAnswer<C>, flume::RecvError> {
        self.0.recv_async().await
    }
}

/// The state of one replication session's answer stream - see
/// `NetworkConnectionStreaming::append_stream`.
///
/// Only an acknowledgement of the whole request lets the stream go on. Everything behind the answer
/// that is not one is dropped: the leader rebuilds this replication from the point that answer
/// names.
#[cfg(not(feature = "sequential-raft-network"))]
struct AppendSession<S, C>
where
    C: RaftTypeConfig,
{
    /// openraft's request stream, `None` once it has answered `None`.
    input: Option<S>,
    /// The connection's request channel.
    sender: flume::Sender<RaftRequest>,
    /// The answers of this session, in request order.
    answers: SessionAnswers<C>,
    /// The sender half of that channel, kept only to drop it once the input is exhausted.
    open: Option<flume::Sender<StreamAnswer<C>>>,
    /// Requests of this session that are on the socket and not answered yet.
    inflight: usize,
    /// Set by the answer that ends the session.
    done: bool,
}

/// What one step of a replication session produced for openraft's answer stream.
#[cfg(not(feature = "sequential-raft-network"))]
enum SessionOutcome<C: RaftTypeConfig> {
    /// Nothing to hand over yet: poll the session again.
    Poll,
    /// The answer of one request, in request order.
    Yield(Result<AppendResult<C>, RPCError<C>>),
    /// The session is over and the answer stream ends.
    End,
}

#[cfg(not(feature = "sequential-raft-network"))]
impl<S, C> AppendSession<S, C>
where
    C: RaftTypeConfig,
    S: Stream<Item = AppendEntriesRequest<C>> + Unpin,
{
    /// The next request openraft has produced, `None` once its stream is exhausted. The borrow is of
    /// the input field alone, which is what lets the answer stream poll for the next request and for
    /// the next answer in the same `select!`.
    async fn next_request(input: &mut Option<S>) -> Option<AppendEntriesRequest<C>> {
        match input.as_mut() {
            None => None,
            Some(input) => input.next().await,
        }
    }

    /// One request onto the socket, and the window slot it takes with it.
    fn request<W>(state: &mut Self, req: Option<AppendEntriesRequest<C>>) -> SessionOutcome<C>
    where
        W: AppendWire<Config = C>,
    {
        let Some(req) = req else {
            // openraft has nothing left to send. Dropping the sender half closes the answers channel
            // with the last answer, and the stream ends with it; a session that stayed open there
            // would sit in front of everything that has to follow on the connection.
            state.input = None;
            state.open = None;
            return SessionOutcome::Poll;
        };

        let prev_log_id = req.prev_log_id.clone();
        // An append request without entries only asks for an ack, which is the request's
        // `prev_log_id` - openraft asserts the ack to be inside the (empty) sent range.
        let last_log_id = req
            .entries
            .last()
            .map(|entry| entry.log_id())
            .or_else(|| prev_log_id.clone());
        let sender = state
            .open
            .clone()
            .expect("the answers channel is open while the input is");
        let ack = W::stream_ack(sender, last_log_id);

        if let Err(err) = state.sender.send(W::request(ack, req)) {
            state.done = true;
            return SessionOutcome::Yield(Err(RPCError::Unreachable(Unreachable::new(&err))));
        }

        state.inflight += 1;
        SessionOutcome::Poll
    }

    /// One answer back to openraft, and the window slot its request frees.
    fn answer<W>(
        state: &mut Self,
        answer: Result<StreamAnswer<C>, flume::RecvError>,
    ) -> SessionOutcome<C>
    where
        W: AppendWire<Config = C>,
    {
        match answer {
            // The answers channel closed: every answer of the session is delivered and openraft
            // has nothing left to send.
            Err(_) if state.input.is_none() => SessionOutcome::End,
            Err(err) => {
                state.done = true;
                SessionOutcome::Yield(Err(RPCError::Unreachable(Unreachable::new(&err))))
            }
            Ok(answer) => {
                state.inflight -= 1;
                let (res, fully_acked) = NetworkConnectionStreaming::stream_answer::<W>(answer);
                state.done = !fully_acked;
                SessionOutcome::Yield(res)
            }
        }
    }
}

#[cfg(feature = "sqlite")]
impl RaftNetworkV2<TypeConfigSqlite> for NetworkConnectionStreaming {
    type SnapshotData = LeasedSnapshot;

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn append_entries(
        &mut self,
        req: AppendEntriesRequest<TypeConfigSqlite>,
        _option: RPCOption,
    ) -> Result<AppendResult<TypeConfigSqlite>, RPCError<TypeConfigSqlite>> {
        self.append_entries_wire::<AppendDb>(req).await
    }

    /// Pipelined onto the connection - see `append_stream`. With `sequential-raft-network` this
    /// override is not compiled and openraft's sequential `stream_append` answers the group.
    #[cfg(not(feature = "sequential-raft-network"))]
    fn stream_append<S>(
        &mut self,
        input: S,
        _option: RPCOption,
    ) -> BoxFuture<'_, OpenAppendStream<'_, TypeConfigSqlite>>
    where
        S: Stream<Item = AppendEntriesRequest<TypeConfigSqlite>> + OptionalSend + Unpin + 'static,
    {
        self.append_stream::<S, AppendDb>(input)
    }

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn vote(
        &mut self,
        req: VoteRequest<TypeConfigSqlite>,
        _option: RPCOption,
    ) -> Result<VoteResponse<TypeConfigSqlite>, RPCError<TypeConfigSqlite>> {
        let (ack, rx) = oneshot::channel();
        match self
            .send(RaftRequest::VoteDB((ack, req)), rx)
            .await
            .map_err(|err| RPCError::Unreachable(Unreachable::new(&err)))?
        {
            RaftStreamResponsePayload::VoteDB(res) => res
                .map(Into::into)
                .map_err(|err| RPCError::Unreachable(Unreachable::new(&err.0))),
            _ => unreachable!(),
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn transfer_leader(
        &mut self,
        req: TransferLeaderRequest<TypeConfigSqlite>,
        _option: RPCOption,
    ) -> Result<TransferLeaderResponse<TypeConfigSqlite>, RPCError<TypeConfigSqlite>> {
        let (ack, rx) = oneshot::channel();
        match self
            .send(RaftRequest::TransferLeaderDB((ack, req)), rx)
            .await
            .map_err(|err| RPCError::Unreachable(Unreachable::new(&err)))?
        {
            RaftStreamResponsePayload::TransferLeaderDB(res) => res
                .map(|inner| inner.map_err(|err| err.0))
                .map_err(|err| RPCError::Unreachable(Unreachable::new(&err.0))),
            _ => unreachable!(),
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfigSqlite>,
        snapshot: SnapshotOf<TypeConfigSqlite, Self::SnapshotData>,
        cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfigSqlite>, StreamingError<TypeConfigSqlite>> {
        tokio::pin!(cancel);
        let meta = snapshot.meta;
        let snapshot = snapshot.snapshot;
        let payload = self
            .chunk_stream(
                vote,
                meta,
                snapshot,
                &mut cancel,
                option,
                RaftRequest::SnapshotDB,
            )
            .await?;
        match payload {
            RaftStreamResponsePayload::SnapshotDB(res) => res.map(Into::into).map_err(|err| err.0),
            _ => unreachable!(),
        }
    }
}

#[cfg(feature = "cache")]
impl RaftNetworkV2<TypeConfigCache> for NetworkConnectionStreaming {
    #[cfg(not(feature = "in-memory-snapshots"))]
    type SnapshotData = tokio::fs::File;
    #[cfg(feature = "in-memory-snapshots")]
    type SnapshotData = std::io::Cursor<Vec<u8>>;

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfigCache>,
        _option: RPCOption,
    ) -> Result<AppendResult<TypeConfigCache>, RPCError<TypeConfigCache>> {
        self.append_entries_wire::<AppendCache>(rpc).await
    }

    /// Pipelined onto the connection - see `append_stream`. With `sequential-raft-network` this
    /// override is not compiled and openraft's sequential `stream_append` answers the group.
    #[cfg(not(feature = "sequential-raft-network"))]
    fn stream_append<S>(
        &mut self,
        input: S,
        _option: RPCOption,
    ) -> BoxFuture<'_, OpenAppendStream<'_, TypeConfigCache>>
    where
        S: Stream<Item = AppendEntriesRequest<TypeConfigCache>> + OptionalSend + Unpin + 'static,
    {
        self.append_stream::<S, AppendCache>(input)
    }

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfigCache>,
        _option: RPCOption,
    ) -> Result<VoteResponse<TypeConfigCache>, RPCError<TypeConfigCache>> {
        let (ack, rx) = oneshot::channel();
        match self
            .send(RaftRequest::VoteCache((ack, rpc)), rx)
            .await
            .map_err(|err| RPCError::Unreachable(Unreachable::new(&err)))?
        {
            RaftStreamResponsePayload::VoteCache(res) => res
                .map(Into::into)
                .map_err(|err| RPCError::Unreachable(Unreachable::new(&err.0))),
            _ => unreachable!(),
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn transfer_leader(
        &mut self,
        rpc: TransferLeaderRequest<TypeConfigCache>,
        _option: RPCOption,
    ) -> Result<TransferLeaderResponse<TypeConfigCache>, RPCError<TypeConfigCache>> {
        let (ack, rx) = oneshot::channel();
        match self
            .send(RaftRequest::TransferLeaderCache((ack, rpc)), rx)
            .await
            .map_err(|err| RPCError::Unreachable(Unreachable::new(&err)))?
        {
            RaftStreamResponsePayload::TransferLeaderCache(res) => res
                .map(|inner| inner.map_err(|err| err.0))
                .map_err(|err| RPCError::Unreachable(Unreachable::new(&err.0))),
            _ => unreachable!(),
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(Debug, level = "debug"))]
    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfigCache>,
        snapshot: SnapshotOf<TypeConfigCache, Self::SnapshotData>,
        cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfigCache>, StreamingError<TypeConfigCache>> {
        tokio::pin!(cancel);
        let meta = snapshot.meta;
        let snapshot = snapshot.snapshot;
        let payload = self
            .chunk_stream(
                vote,
                meta,
                snapshot,
                &mut cancel,
                option,
                RaftRequest::SnapshotCache,
            )
            .await?;
        match payload {
            RaftStreamResponsePayload::SnapshotCache(res) => {
                res.map(Into::into).map_err(|err| err.0)
            }
            _ => unreachable!(),
        }
    }
}

impl NetworkConnectionStreaming {
    #[cfg(any(feature = "cache", feature = "sqlite"))]
    /// openraft 0.10 hands the network a whole snapshot instead of a payload, so the chunking
    /// over the WebSocket is ours again: every chunk is one message with its own ack, and only
    /// the last one is answered with the real response.
    ///
    /// Every answer has a deadline, because openraft does not limit how long a snapshot takes: an
    /// answer that never comes would keep the follower out of the cluster for good. A missed
    /// deadline drops the connection, and openraft sends the snapshot again on a new one.
    async fn chunk_stream<C, R>(
        &mut self,
        vote: WireVote,
        meta: WireSnapshotMeta,
        mut data: R,
        mut cancel: impl Future<Output = ReplicationClosed> + Unpin,
        option: RPCOption,
        snapshot_request: SnapshotRequestFn,
    ) -> Result<RaftStreamResponsePayload, StreamingError<C>>
    where
        C: RaftTypeConfig,
        R: tokio::io::AsyncRead + Unpin + OptionalSend,
    {
        use tokio::io::AsyncReadExt;

        let chunk_ttl = option.hard_ttl().max(SNAPSHOT_CHUNK_TTL_MIN);
        let chunk_size = option.snapshot_chunk_size().unwrap_or(WIRE_CHUNK_BYTES);
        let mut buf = vec![0u8; chunk_size];
        let mut first = true;

        // The vote and the meta travel with every chunk of one snapshot and never change inside it,
        // so both are put into their wire shape once for the whole stream. A meta carries the group's
        // membership, and building it per chunk would copy that membership for every 4 MiB of data.
        let vote = DtoVote::from(vote);
        let meta = DtoSnapshotMeta::from(meta);

        loop {
            let read = data
                .read(&mut buf)
                .await
                .map_err(|err| StreamingError::Unreachable(Unreachable::new(&err)))?;
            let last = read == 0;

            let (ack, rx) = oneshot::channel();
            let req = SnapshotWireRequest {
                request_id: 0,
                vote,
                meta: meta.clone(),
                data: buf[..read].to_vec(),
                first,
                last,
            };
            first = false;

            let ttl = if last {
                chunk_ttl.saturating_mul(SNAPSHOT_INSTALL_TTL_FACTOR)
            } else {
                chunk_ttl
            };
            let answer = select! {
                answer = time::timeout(ttl, self.send(snapshot_request((ack, req)), rx)) => answer,
                closed = &mut cancel => return Err(StreamingError::Closed(closed)),
            };
            let Ok(payload) = answer else {
                let err = Error::Connect(format!(
                    "Node {} did not answer a snapshot chunk within {ttl:?} (last chunk: {last})",
                    self.node.id
                ));
                error!("{err}");
                // The request channel is unbounded, so this never fails on a full queue.
                let _ = self.sender.try_send(RaftRequest::Reconnect);
                return Err(StreamingError::Unreachable(Unreachable::new(&err)));
            };
            let payload =
                payload.map_err(|err| StreamingError::Unreachable(Unreachable::new(&err)))?;

            if last {
                return Ok(payload);
            }
        }
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    #[cfg(not(feature = "sequential-raft-network"))]
    use openraft::type_config::alias::EntryOf;

    #[cfg(not(feature = "sequential-raft-network"))]
    use crate::dto::{DtoAppendEntriesResponse, DtoVoteResponse};
    #[cfg(not(feature = "sequential-raft-network"))]
    use crate::store::state_machine::sqlite::state_machine::{Query, QueryWrite};

    #[cfg(not(feature = "sequential-raft-network"))]
    fn log_id_of(index: u64) -> LogIdOf<TypeConfigSqlite> {
        LogIdOf::<TypeConfigSqlite>::from(LogId {
            leader_id: LeaderId {
                term: 1u64,
                node_id: 1u64,
            },
            index,
        })
    }

    /// One append request carrying a single entry, which is what a replication stream produces for
    /// a write.
    #[cfg(not(feature = "sequential-raft-network"))]
    fn append_with_entry(index: u64) -> AppendEntriesRequest<TypeConfigSqlite> {
        AppendEntriesRequest::<TypeConfigSqlite> {
            vote: VoteOf::<TypeConfigSqlite>::from(Vote::new_committed(1, 1)),
            prev_log_id: Some(log_id_of(index)),
            leader_commit: None,
            entries: vec![EntryOf::<TypeConfigSqlite>::new_normal(
                log_id_of(index + 1),
                QueryWrite::Execute(Query {
                    sql: "INSERT INTO _bench (id, ts, name) VALUES ($1, $2, $3)".into(),
                    params: Vec::new(),
                }),
            )],
        }
    }
    use super::*;
    use crate::store::state_machine::sqlite::TypeConfigSqlite;
    #[cfg(not(feature = "sequential-raft-network"))]
    use futures_util::StreamExt;
    #[cfg(not(feature = "sequential-raft-network"))]
    use futures_util::stream;
    use openraft::Vote;
    #[cfg(not(feature = "sequential-raft-network"))]
    use openraft::entry::RaftEntry;
    #[cfg(not(feature = "sequential-raft-network"))]
    use openraft::impls::leader_id_adv::LeaderId;
    #[cfg(not(feature = "sequential-raft-network"))]
    use openraft::log_id::LogId;
    #[cfg(not(feature = "sequential-raft-network"))]
    use openraft::type_config::alias::LogIdOf;
    #[cfg(not(feature = "sequential-raft-network"))]
    use openraft::type_config::alias::VoteOf;

    /// A replication stream is pipelined: every request openraft produces goes onto the socket
    /// while the answers of the ones before it are still outstanding. A stream that waited for an
    /// answer before it sent the next request would run at one round trip per append, which is what
    /// the throughput of a whole cluster is decided by.
    #[cfg(not(feature = "sequential-raft-network"))]
    #[tokio::test]
    async fn append_stream_sends_every_request_before_it_answers_any() {
        let (tx, rx) = flume::unbounded();
        let conn = NetworkConnectionStreaming {
            node: Node::from("2 127.0.0.1:5100 127.0.0.1:5200"),
            sender: tx,
            task: None,
        };
        let requests: Vec<_> = (1..=3u64).map(append_with_entry).collect();
        // The progress an answer reports is the last entry of its request, which is what the
        // transport hands back to openraft as the acknowledged range.
        let expected: Vec<_> = requests
            .iter()
            .map(|req| {
                Ok(Ok(Some(
                    req.entries.last().expect("a fixture entry").log_id(),
                )))
            })
            .collect();

        let answers = tokio::spawn(async move {
            let mut answers = Box::pin(
                conn.append_stream::<_, AppendDb>(stream::iter(requests))
                    .await
                    .expect("the append stream opened"),
            );
            let mut got = Vec::new();
            while let Some(res) = answers.next().await {
                got.push(res);
            }
            got
        });

        // The socket side of the test: take the requests, keep the answers back until all of them
        // are on the socket.
        let mut acks = Vec::new();
        for _ in 0..3 {
            let req = time::timeout(Duration::from_millis(500), rx.recv_async())
                .await
                .expect("a request never reached the socket")
                .expect("the request channel is closed");
            let RaftRequest::AppendDB((AckTarget::AppendDb(ack), req)) = req else {
                panic!("unexpected request on the socket: {req:?}")
            };
            // A follower that took everything acknowledges the request's last entry.
            acks.push((ack, req.entries.last().expect("a fixture entry").log_id()));
        }
        assert!(
            rx.try_recv().is_err(),
            "the stream sent more requests than its input had"
        );

        for (ack, acked) in acks {
            assert!(
                ack.answer(Ok(RaftStreamResponsePayload::AppendDB(Ok(
                    DtoAppendEntriesResponse::Ack(Some(acked.into())),
                )))),
                "the answer was not taken"
            );
        }

        let got = time::timeout(Duration::from_millis(500), answers)
            .await
            .expect("the stream stalled")
            .expect("the answering task panicked");
        assert_eq!(got, expected);
    }

    /// An answer that is not the whole request ends the session: everything behind it is dropped
    /// and the leader rebuilds the replication from the point that answer names.
    #[cfg(not(feature = "sequential-raft-network"))]
    #[tokio::test]
    async fn append_stream_stops_after_an_answer_that_is_not_the_whole_request() {
        let (tx, rx) = flume::unbounded();
        let conn = NetworkConnectionStreaming {
            node: Node::from("2 127.0.0.1:5100 127.0.0.1:5200"),
            sender: tx,
            task: None,
        };
        let requests: Vec<_> = (1..=3u64).map(append_with_entry).collect();

        // The stream only sends when it is polled, so it runs beside the test.
        let answers = tokio::spawn(async move {
            let mut answers = Box::pin(
                conn.append_stream::<_, AppendDb>(stream::iter(requests))
                    .await
                    .expect("the append stream opened"),
            );
            let mut got = Vec::new();
            while let Some(res) = answers.next().await {
                got.push(res);
            }
            got
        });

        let first = time::timeout(Duration::from_millis(500), rx.recv_async())
            .await
            .expect("a request never reached the socket")
            .expect("the request channel is closed");
        let RaftRequest::AppendDB((AckTarget::AppendDb(ack), req)) = first else {
            panic!("unexpected request on the socket: {first:?}")
        };
        // The follower took everything before the request's entries, which is inside its range but
        // not its end.
        let partial = req.prev_log_id.expect("a fixture prev log id");
        assert!(
            ack.answer(Ok(RaftStreamResponsePayload::AppendDB(Ok(
                DtoAppendEntriesResponse::Ack(Some(partial.into())),
            )))),
            "the answer was not taken"
        );

        let got = time::timeout(Duration::from_millis(500), answers)
            .await
            .expect("the stream stalled")
            .expect("the answering task panicked");
        assert_eq!(
            got,
            vec![Ok(Ok(Some(partial)))],
            "the stream went on after an answer that was not the whole request"
        );
    }

    /// One `chunk_stream` call against a socket the test plays. The configured deadline is `0`, so
    /// every chunk gets `SNAPSHOT_CHUNK_TTL_MIN`.
    fn stream_test_snapshot(
        data: &'static [u8],
    ) -> (
        flume::Receiver<RaftRequest>,
        JoinHandle<Result<RaftStreamResponsePayload, StreamingError<TypeConfigSqlite>>>,
    ) {
        let (tx, rx) = flume::unbounded();
        let mut conn = NetworkConnectionStreaming {
            node: Node::from("2 127.0.0.1:5100 127.0.0.1:5200"),
            sender: tx,
            task: None,
        };
        let res = tokio::spawn(async move {
            conn.chunk_stream(
                openraft::type_config::alias::VoteOf::<TypeConfigSqlite>::from(
                    Vote::new_committed(1, 1),
                ),
                openraft::type_config::alias::SnapshotMetaOf::<TypeConfigSqlite>::default(),
                data,
                Box::pin(std::future::pending::<ReplicationClosed>()),
                RPCOption::new(Duration::ZERO),
                RaftRequest::SnapshotDB,
            )
            .await
        });
        (rx, res)
    }

    async fn next_snapshot_chunk(rx: &flume::Receiver<RaftRequest>) -> (Ack, SnapshotWireRequest) {
        let req = time::timeout(Duration::from_millis(500), rx.recv_async())
            .await
            .expect("a chunk never reached the socket")
            .expect("the request channel is closed");
        let RaftRequest::SnapshotDB(chunk) = req else {
            panic!("unexpected request on the socket: {req:?}")
        };
        chunk
    }

    fn snapshot_answer() -> Result<RaftStreamResponsePayload, Error> {
        Ok(RaftStreamResponsePayload::SnapshotDB(Ok(
            SnapshotResponse::<TypeConfigSqlite>::new(Vote::new_committed(1, 1)).into(),
        )))
    }

    /// A follower that never answers a chunk must not hold the snapshot stream forever, and the
    /// connection has to go with it, because its reorder buffer would hold back later answers.
    #[tokio::test]
    async fn an_unanswered_snapshot_chunk_ends_the_stream_and_the_connection() {
        let (rx, res) = stream_test_snapshot(b"snapshot");
        let (_ack, chunk) = next_snapshot_chunk(&rx).await;
        assert!(chunk.first && !chunk.last);

        let res = time::timeout(Duration::from_secs(5), res)
            .await
            .expect("the stream waits forever")
            .unwrap();
        assert!(
            matches!(res, Err(StreamingError::Unreachable(_))),
            "{res:?}"
        );
        assert!(matches!(rx.try_recv(), Ok(RaftRequest::Reconnect)));
    }

    /// The last chunk is answered after the follower has installed the snapshot, so it may take
    /// longer than a plain chunk.
    #[tokio::test]
    async fn the_last_snapshot_chunk_may_take_longer_than_the_others() {
        let (rx, res) = stream_test_snapshot(b"snapshot");
        let (ack, _) = next_snapshot_chunk(&rx).await;
        ack.send(snapshot_answer()).unwrap();

        let (ack, chunk) = next_snapshot_chunk(&rx).await;
        assert!(chunk.last);
        time::sleep(SNAPSHOT_CHUNK_TTL_MIN + Duration::from_millis(500)).await;
        ack.send(snapshot_answer())
            .expect("the stream gave up on a running install");
        assert!(res.await.unwrap().is_ok());
    }

    /// A configured deadline of `0` must not fail every chunk at once, which would reconnect and
    /// send the snapshot again forever.
    #[tokio::test]
    async fn a_zero_snapshot_timeout_still_leaves_time_for_an_answer() {
        let (rx, res) = stream_test_snapshot(b"snapshot");
        for _ in 0..2 {
            let (ack, _) = next_snapshot_chunk(&rx).await;
            time::sleep(Duration::from_millis(100)).await;
            ack.send(snapshot_answer())
                .expect("the stream did not wait for the answer");
        }
        assert!(res.await.unwrap().is_ok());
        // Dropping the connection sends the `Shutdown`; a `Reconnect` would come before it.
        assert!(matches!(rx.try_recv(), Ok(RaftRequest::Shutdown)));
    }

    /// A request that is queued when the connection task ends must fail, not wait forever.
    #[tokio::test]
    async fn a_stopped_raft_fails_the_requests_still_queued() {
        let (tx, rx) = flume::unbounded();
        let (ack, answer) = oneshot::channel();
        let vote = VoteRequest::<TypeConfigSqlite>::new(Vote::new_committed(1, 1), None);
        tx.send(RaftRequest::VoteDB((ack, vote))).unwrap();

        NetworkStreaming::ws_handler(
            1,
            RaftType::Sqlite,
            Node::from("2 127.0.0.1:5100 127.0.0.1:5200"),
            None,
            Vec::new(),
            rx,
            100,
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
        )
        .await;

        let answer = time::timeout(Duration::from_millis(500), answer)
            .await
            .expect("the caller waits forever");
        assert!(matches!(answer, Ok(Err(_)) | Err(_)), "{answer:?}");
    }

    /// The reorder buffer of a connection delivers answers in request order, whatever order the
    /// server answered them in: an answer naming a later request waits until the request the
    /// connection expects next is answered, and everything queued behind it goes with it.
    #[tokio::test]
    async fn in_flight_delivers_answers_in_request_order() {
        let mut in_flight = InFlight::new();
        let (ack_1, mut rx_1) = oneshot::channel();
        let (ack_2, mut rx_2) = oneshot::channel();
        let (ack_3, mut rx_3) = oneshot::channel();
        // The answers below are `VoteDB` payloads, which is the request kind the report has to name.
        in_flight.push(10, AckTarget::Call(ack_1), RequestKind::VoteDB);
        in_flight.push(11, AckTarget::Call(ack_2), RequestKind::VoteDB);
        in_flight.push(12, AckTarget::Call(ack_3), RequestKind::VoteDB);

        let vote = |term| {
            RaftStreamResponsePayload::VoteDB(Ok(DtoVoteResponse::from(VoteResponse::<
                TypeConfigSqlite,
            >::new(
                Vote::new_committed(term, 1),
                None,
                true,
            ))))
        };

        // The server answered the two later requests first.
        assert!(in_flight.answer(11, vote(2)));
        assert!(
            rx_1.try_recv().is_err(),
            "the expected request was answered"
        );
        assert!(in_flight.answer(12, vote(3)));
        assert!(
            rx_2.try_recv().is_err(),
            "an answer was delivered before the one it waits behind"
        );

        assert!(in_flight.answer(10, vote(1)));
        assert!(rx_1.try_recv().is_ok());
        assert!(rx_2.try_recv().is_ok());
        assert!(rx_3.try_recv().is_ok());

        assert!(
            !in_flight.answer(99, vote(4)),
            "an answer to a request that was never sent was delivered"
        );
    }
}
