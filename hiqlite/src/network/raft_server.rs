use crate::dto::{
    DtoAppDataOf, DtoAppendEntriesRequest, DtoAppendEntriesResponse, DtoMembership, DtoRaftError,
    DtoSnapshotMeta, DtoSnapshotResponse, DtoStreamingError, DtoTransferLeaderError,
    DtoTransferLeaderRequest, DtoVote, DtoVoteRequest, DtoVoteResponse,
};
use crate::helpers::{deserialize, serialize};
use crate::network::handshake::HandshakeSecret;
use crate::network::{
    AppStateExt, ChunkAssembler, Error, WIRE_CHUNK_BYTES, WireChunk, WireEnvelope, WriteQueue,
};
use axum::response::IntoResponse;
use bincode_next::{Decode, Encode};
use fastwebsockets::{FragmentCollectorRead, Frame, OpCode, Payload, WebSocketWrite, upgrade};
use openraft::ErrorSubject;
use openraft::ErrorVerb;
use openraft::StorageError;
use openraft::errors::{ErrorSource, Fatal, NodeNotFound, RaftError, StreamingError, Unreachable};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::select;
use tokio::sync::{Mutex, MutexGuard};
use tokio::task;
use tracing::{debug, error, warn};

#[cfg(feature = "cache")]
use crate::store::state_machine::memory::TypeConfigCache;
#[cfg(feature = "sqlite")]
use crate::store::state_machine::sqlite::TypeConfigSqlite;
#[cfg(feature = "sqlite")]
use crate::store::state_machine::sqlite::snapshot_builder::{
    LeasedSnapshot, SNAPSHOT_RECEIVE_FILE,
};

#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::raft::{AppendEntriesRequest, SnapshotResponse};
#[cfg(any(feature = "cache", feature = "sqlite"))]
use openraft::type_config::alias::SnapshotOf;

#[allow(clippy::enum_variant_names)]
#[derive(Debug, PartialEq, Encode, Decode)]
pub enum RaftStreamRequest {
    #[cfg(feature = "sqlite")]
    AppendDB(
        (
            usize,
            DtoAppendEntriesRequest<DtoAppDataOf<TypeConfigSqlite>, DtoMembership>,
        ),
    ),
    #[cfg(feature = "sqlite")]
    VoteDB((usize, DtoVoteRequest)),
    #[cfg(feature = "sqlite")]
    SnapshotDB(SnapshotWireRequest),
    #[cfg(feature = "sqlite")]
    TransferLeaderDB((usize, DtoTransferLeaderRequest)),

    #[cfg(feature = "cache")]
    AppendCache(
        (
            usize,
            DtoAppendEntriesRequest<DtoAppDataOf<TypeConfigCache>, DtoMembership>,
        ),
    ),
    #[cfg(feature = "cache")]
    VoteCache((usize, DtoVoteRequest)),
    #[cfg(feature = "cache")]
    SnapshotCache(SnapshotWireRequest),
    #[cfg(feature = "cache")]
    TransferLeaderCache((usize, DtoTransferLeaderRequest)),
}

impl RaftStreamRequest {
    /// The request kind, for the log lines that have to name a request a connection is waiting on.
    pub(crate) fn kind(&self) -> RequestKind {
        match self {
            #[cfg(feature = "sqlite")]
            Self::AppendDB(_) => RequestKind::AppendDB,
            #[cfg(feature = "sqlite")]
            Self::VoteDB(_) => RequestKind::VoteDB,
            #[cfg(feature = "sqlite")]
            Self::SnapshotDB(_) => RequestKind::SnapshotDB,
            #[cfg(feature = "sqlite")]
            Self::TransferLeaderDB(_) => RequestKind::TransferLeaderDB,
            #[cfg(feature = "cache")]
            Self::AppendCache(_) => RequestKind::AppendCache,
            #[cfg(feature = "cache")]
            Self::VoteCache(_) => RequestKind::VoteCache,
            #[cfg(feature = "cache")]
            Self::SnapshotCache(_) => RequestKind::SnapshotCache,
            #[cfg(feature = "cache")]
            Self::TransferLeaderCache(_) => RequestKind::TransferLeaderCache,
        }
    }
}

/// The kind of a Raft request, as the code a transport buffers with the request id.
///
/// A stall report has to name what a connection waits for, and the reorder buffer keeps one of
/// these per request in flight. `#[repr(u8)]` makes the variant its own code, so the buffer stores
/// a byte and not a name, and `Debug` prints the name of the variant when the report is built.
/// Codes are stable across releases, because they are written into log lines people compare.
// The variant names are the log names: each one is the request enum variant of the group it names,
// so a stall report reads exactly like the request it waits for. `RaftStreamRequest` carries the
// same allow for the same reason.
#[allow(clippy::enum_variant_names)]
// Network types should be stable across selected features
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RequestKind {
    AppendDB = 0,
    VoteDB = 1,
    SnapshotDB = 2,
    TransferLeaderDB = 3,
    AppendCache = 4,
    VoteCache = 5,
    SnapshotCache = 6,
    TransferLeaderCache = 7,
}

impl RequestKind {
    /// The kind a stored code stands for, `None` for a code no kind uses.
    ///
    /// Codes are stable, so a code read back from a log line of any build decodes the same kind. A
    /// code above the last one is a corrupt value, and the caller prints a `?` for it instead of
    /// guessing a kind.
    pub(crate) fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::AppendDB),
            1 => Some(Self::VoteDB),
            2 => Some(Self::SnapshotDB),
            3 => Some(Self::TransferLeaderDB),
            4 => Some(Self::AppendCache),
            5 => Some(Self::VoteCache),
            6 => Some(Self::SnapshotCache),
            7 => Some(Self::TransferLeaderCache),
            _ => None,
        }
    }
}

/// One chunk of a streamed snapshot. openraft hands the network the snapshot data instead
/// of a payload, so the chunking stays ours and `vote` + `meta` travel with every chunk.
#[derive(Debug, PartialEq, Encode, Decode)]
pub struct SnapshotWireRequest {
    pub request_id: usize,
    pub vote: DtoVote,
    pub meta: DtoSnapshotMeta,
    pub data: Vec<u8>,
    pub first: bool,
    pub last: bool,
}

#[derive(Debug, Encode, Decode)]
pub struct RaftStreamResponse {
    pub request_id: usize,
    pub payload: RaftStreamResponsePayload,
}

#[allow(clippy::enum_variant_names)]
#[derive(Debug, Encode, Decode)]
pub enum RaftStreamResponsePayload {
    #[cfg(feature = "sqlite")]
    AppendDB(Result<DtoAppendEntriesResponse, DtoRaftError<TypeConfigSqlite>>),
    #[cfg(feature = "sqlite")]
    VoteDB(Result<DtoVoteResponse, DtoRaftError<TypeConfigSqlite>>),
    #[cfg(feature = "sqlite")]
    SnapshotDB(Result<DtoSnapshotResponse, DtoStreamingError<TypeConfigSqlite>>),
    #[cfg(feature = "sqlite")]
    TransferLeaderDB(
        Result<
            Result<(), DtoTransferLeaderError<TypeConfigSqlite>>,
            DtoRaftError<TypeConfigSqlite>,
        >,
    ),

    #[cfg(feature = "cache")]
    AppendCache(Result<DtoAppendEntriesResponse, DtoRaftError<TypeConfigCache>>),
    #[cfg(feature = "cache")]
    VoteCache(Result<DtoVoteResponse, DtoRaftError<TypeConfigCache>>),
    #[cfg(feature = "cache")]
    SnapshotCache(Result<DtoSnapshotResponse, DtoStreamingError<TypeConfigCache>>),
    #[cfg(feature = "cache")]
    TransferLeaderCache(
        Result<Result<(), DtoTransferLeaderError<TypeConfigCache>>, DtoRaftError<TypeConfigCache>>,
    ),
}

#[derive(Debug)]
pub(crate) enum WsWriteMsg {
    /// Serialized [`WireEnvelope`] of a response, with the id of the request it answers. The id is
    /// what the pieces of an oversized answer are tagged with.
    Payload(usize, Vec<u8>),
    /// A frame the WebSocket library generated and obligates us to send back to the peer:
    /// a Pong in response to a Ping, or the echo of a Close frame. `payload` is the raw
    /// payload of the corresponding inbound frame, `opcode` tells us which one it was.
    ObligatedSend {
        opcode: OpCode,
        payload: Vec<u8>,
    },
    Break,
}

pub async fn stream_cache(
    state: AppStateExt,
    ws: upgrade::IncomingUpgrade,
) -> Result<impl IntoResponse, Error> {
    tracing::info!("Incoming WebSocket stream for Cache");

    #[cfg(feature = "cache")]
    {
        if !state.raft_cache.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Cache Raft still starting up - rejecting streaming connection");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_cache.is_raft_stopped.load(Ordering::Relaxed) {
            warn!("Cache Raft has been stopped - rejecting streaming connection");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }

    tracing::info!("WebSocket cache stream request accepted");

    let (response, socket) = ws.upgrade()?;
    tokio::task::spawn(Box::pin(async move {
        if let Err(err) = handle_socket(state, socket).await {
            debug!("Cache WebSocket stream closed: {}", err);
        }
    }));

    Ok(response)
}

pub async fn stream_sqlite(
    state: AppStateExt,
    ws: upgrade::IncomingUpgrade,
) -> Result<impl IntoResponse, Error> {
    tracing::info!("Incoming WebSocket stream for SQLite");

    #[cfg(feature = "sqlite")]
    {
        if !state.raft_db.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Sqlite Raft still starting up - rejecting streaming connection");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_db.is_raft_stopped.load(Ordering::Relaxed) {
            warn!("Sqlite Raft has been stopped - rejecting streaming connection");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }

    tracing::info!("WebSocket sqlite stream request accepted");

    let (response, socket) = ws.upgrade()?;
    tokio::task::spawn(Box::pin(async move {
        if let Err(err) = handle_socket(state, socket).await {
            debug!("SQLite WebSocket stream closed: {}", err);
        }
    }));

    Ok(response)
}

/// The socket of a peer's heartbeat worker: read the request, answer it, in one task.
///
/// `Trigger::heartbeat()` reaches openraft's heartbeat worker, and the worker sends its ack request
/// on the socket of this endpoint, so a request here is an append without entries. The answer goes
/// out on the same socket, which is the traffic that tells the leader its peer is alive.
async fn handle_heartbeat_socket(
    state: AppStateExt,
    socket: upgrade::UpgradeFut,
) -> Result<(), fastwebsockets::WebSocketError> {
    let conn_id = next_conn_id();
    let mut ws = socket.await?;
    ws.set_auto_close(true);

    // The peer opens this socket the way it opens every Raft socket, handshake included.
    if let Err(err) = HandshakeSecret::server(&mut ws, state.secret_raft.as_bytes()).await {
        error!("Error during the heartbeat socket handshake: {}", err);
        ws.write_frame(Frame::close(1000, b"Invalid Handshake"))
            .await?;
        return Ok(());
    }

    loop {
        let frame = match ws.read_frame().await {
            Ok(frame) => frame,
            Err(err) => {
                debug!("Raft heartbeat socket closed: {}", err);
                break;
            }
        };

        // A heartbeat request is small by construction, so one binary frame is the whole request.
        let req = match frame.opcode {
            OpCode::Binary => {
                match deserialize::<WireEnvelope<RaftStreamRequest>>(&frame.payload) {
                    Ok(WireEnvelope::Message(req)) => req,
                    Ok(WireEnvelope::Chunk(_)) => {
                        warn!("A chunked request on a heartbeat socket is a bug in the transport");
                        continue;
                    }
                    Err(err) => {
                        error!("Error deserializing a heartbeat request: {}", err);
                        break;
                    }
                }
            }
            OpCode::Close => break,
            _ => continue,
        };

        let Some((request_id, payload)) = handle_request(&state, conn_id, req).await else {
            break;
        };

        ws.write_frame(Frame::binary(Payload::from(
            serialize(&WireEnvelope::Message(RaftStreamResponse {
                request_id,
                payload,
            }))
            .expect("a Raft heartbeat answer must serialize"),
        )))
        .await?;
    }

    Ok(())
}

pub async fn stream_cache_heartbeat(
    state: AppStateExt,
    ws: upgrade::IncomingUpgrade,
) -> Result<impl IntoResponse, Error> {
    debug!("Incoming heartbeat socket for Cache");

    #[cfg(feature = "cache")]
    {
        if !state.raft_cache.is_startup_finished.load(Ordering::Relaxed) {
            debug!("Cache Raft still starting up - rejecting the heartbeat socket");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_cache.is_raft_stopped.load(Ordering::Relaxed) {
            debug!("Cache Raft has been stopped - rejecting the heartbeat socket");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }

    let (response, socket) = ws.upgrade()?;
    tokio::task::spawn(Box::pin(async move {
        if let Err(err) = handle_heartbeat_socket(state, socket).await {
            debug!("Cache heartbeat socket closed: {}", err);
        }
    }));

    Ok(response)
}

pub async fn stream_sqlite_heartbeat(
    state: AppStateExt,
    ws: upgrade::IncomingUpgrade,
) -> Result<impl IntoResponse, Error> {
    debug!("Incoming heartbeat socket for SQLite");

    #[cfg(feature = "sqlite")]
    {
        if !state.raft_db.is_startup_finished.load(Ordering::Relaxed) {
            debug!("Sqlite Raft still starting up - rejecting the heartbeat socket");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_db.is_raft_stopped.load(Ordering::Relaxed) {
            debug!("Sqlite Raft has been stopped - rejecting the heartbeat socket");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }

    let (response, socket) = ws.upgrade()?;
    tokio::task::spawn(Box::pin(async move {
        if let Err(err) = handle_heartbeat_socket(state, socket).await {
            debug!("SQLite heartbeat socket closed: {}", err);
        }
    }));

    Ok(response)
}

/// One request of a peer answered, and the answer's id with it.
///
/// `None` is the connection ending: the node's Raft has stopped, which every route answers the same
/// way. Requests run in the order a peer sent them, because openraft takes the answers of a
/// connection in that order.
async fn handle_request(
    state: &AppStateExt,
    conn_id: u64,
    req: RaftStreamRequest,
) -> Option<(usize, RaftStreamResponsePayload)> {
    let (request_id, payload) = match req {
        #[cfg(feature = "sqlite")]
        RaftStreamRequest::AppendDB((request_id, req)) => {
            let req = match AppendEntriesRequest::<TypeConfigSqlite>::try_from(req) {
                Ok(req) => req,
                Err(err) => {
                    error!("A peer sent a membership with a voter that has no node: {err}");
                    return Some((
                        request_id,
                        RaftStreamResponsePayload::AppendDB(Err(DtoRaftError(RaftError::Fatal(
                            Fatal::StorageError(peer_membership_rejected(
                                ErrorSubject::Logs,
                                ErrorVerb::Read,
                                request_id,
                                &err,
                            )),
                        )))),
                    ));
                }
            };
            let res = state.raft_db.raft.append_entries(req).await;
            if let Err(RaftError::Fatal(Fatal::Stopped)) = &res {
                debug!("Raft DB stopped - exiting");
                state.raft_db.is_raft_stopped.store(true, Ordering::Relaxed);
                return None;
            }
            (
                request_id,
                RaftStreamResponsePayload::AppendDB(
                    res.map(DtoAppendEntriesResponse::from)
                        .map_err(DtoRaftError),
                ),
            )
        }
        #[cfg(feature = "sqlite")]
        RaftStreamRequest::SnapshotDB(req) => {
            let request_id = req.request_id;
            let res = snapshot_chunk_db(state, conn_id, req).await;
            (
                request_id,
                RaftStreamResponsePayload::SnapshotDB(
                    res.map(DtoSnapshotResponse::from)
                        .map_err(DtoStreamingError),
                ),
            )
        }

        #[cfg(feature = "cache")]
        RaftStreamRequest::AppendCache((request_id, req)) => {
            let req = match AppendEntriesRequest::<TypeConfigCache>::try_from(req) {
                Ok(req) => req,
                Err(err) => {
                    error!("A peer sent a membership with a voter that has no node: {err}");
                    return Some((
                        request_id,
                        RaftStreamResponsePayload::AppendCache(Err(DtoRaftError(
                            RaftError::Fatal(Fatal::StorageError(peer_membership_rejected(
                                ErrorSubject::Logs,
                                ErrorVerb::Read,
                                request_id,
                                &err,
                            ))),
                        ))),
                    ));
                }
            };
            let res = state.raft_cache.raft.append_entries(req).await;
            if let Err(RaftError::Fatal(Fatal::Stopped)) = &res {
                debug!("Raft Cache stopped - exiting");
                state
                    .raft_cache
                    .is_raft_stopped
                    .store(true, Ordering::Relaxed);
                return None;
            }
            (
                request_id,
                RaftStreamResponsePayload::AppendCache(
                    res.map(DtoAppendEntriesResponse::from)
                        .map_err(DtoRaftError),
                ),
            )
        }
        #[cfg(feature = "cache")]
        RaftStreamRequest::SnapshotCache(req) => {
            let request_id = req.request_id;
            let res = snapshot_chunk_cache(state, conn_id, req).await;
            (
                request_id,
                RaftStreamResponsePayload::SnapshotCache(
                    res.map(DtoSnapshotResponse::from)
                        .map_err(DtoStreamingError),
                ),
            )
        }

        #[cfg(feature = "sqlite")]
        RaftStreamRequest::VoteDB((request_id, req)) => (
            request_id,
            RaftStreamResponsePayload::VoteDB(
                state
                    .raft_db
                    .raft
                    .vote(req.into())
                    .await
                    .map(DtoVoteResponse::from)
                    .map_err(DtoRaftError),
            ),
        ),
        #[cfg(feature = "sqlite")]
        RaftStreamRequest::TransferLeaderDB((request_id, req)) => {
            let res = state
                .raft_db
                .raft
                .handle_transfer_leader(req.into())
                .await
                .map_err(RaftError::Fatal);
            (
                request_id,
                RaftStreamResponsePayload::TransferLeaderDB(
                    res.map(|inner| inner.map_err(DtoTransferLeaderError))
                        .map_err(DtoRaftError),
                ),
            )
        }

        #[cfg(feature = "cache")]
        RaftStreamRequest::VoteCache((request_id, req)) => (
            request_id,
            RaftStreamResponsePayload::VoteCache(
                state
                    .raft_cache
                    .raft
                    .vote(req.into())
                    .await
                    .map(DtoVoteResponse::from)
                    .map_err(DtoRaftError),
            ),
        ),
        #[cfg(feature = "cache")]
        RaftStreamRequest::TransferLeaderCache((request_id, req)) => {
            let res = state
                .raft_cache
                .raft
                .handle_transfer_leader(req.into())
                .await
                .map_err(RaftError::Fatal);
            (
                request_id,
                RaftStreamResponsePayload::TransferLeaderCache(
                    res.map(|inner| inner.map_err(DtoTransferLeaderError))
                        .map_err(DtoRaftError),
                ),
            )
        }
    };
    Some((request_id, payload))
}

/// One answer onto a Raft socket, in pieces when it is bigger than one chunk.
/// What one frame of a peer leaves us with: a finished request, a frame with nothing to answer, or
/// the socket having ended.
enum Inbound {
    Request(RaftStreamRequest),
    Nothing,
    End,
}

/// One frame of a peer sorted into its request, chunks assembled. A peer sends a request that is
/// bigger than one chunk in pieces, and only the finished one goes on to the state machine.
fn decode_request(chunks: &mut ChunkAssembler, frame: &Frame) -> Inbound {
    match frame.opcode {
        OpCode::Close => {
            debug!("received Close frame in server stream");
            Inbound::End
        }
        OpCode::Binary => {
            let bytes = &*frame.payload;
            match deserialize::<WireEnvelope<RaftStreamRequest>>(bytes) {
                Ok(WireEnvelope::Message(req)) => Inbound::Request(req),
                Ok(WireEnvelope::Chunk(chunk)) => {
                    let Some(bytes) = chunks.take(&chunk) else {
                        return Inbound::Nothing;
                    };
                    match deserialize::<WireEnvelope<RaftStreamRequest>>(&bytes) {
                        Ok(WireEnvelope::Message(req)) => Inbound::Request(req),
                        Ok(WireEnvelope::Chunk(_)) => {
                            // Never the bytes: a reassembled message is as big as the peer made it,
                            // and this line runs before the connection ends.
                            error!(
                                "A reassembled request for group {} carries chunks again, {} bytes",
                                chunk.group,
                                bytes.len()
                            );
                            Inbound::End
                        }
                        Err(err) => {
                            error!("Error deserializing a reassembled request: {err:?}");
                            Inbound::End
                        }
                    }
                }
                Err(err) => {
                    error!("Error deserializing RaftStreamRequest: {:?}", err);
                    Inbound::End
                }
            }
        }
        _ => {
            warn!("Non binary payload received - exiting");
            Inbound::End
        }
    }
}

async fn write_answer<W>(
    write: &mut WebSocketWrite<W>,
    bytes: Vec<u8>,
    id: usize,
) -> Result<(), fastwebsockets::WebSocketError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    if bytes.len() > WIRE_CHUNK_BYTES {
        // An answer bigger than one chunk goes out in pieces, which the leader puts back together
        // before openraft sees it.
        let last = bytes.len().div_ceil(WIRE_CHUNK_BYTES);
        warn!(
            "Raft answer to request {id} is {} bytes, sending {last} chunks",
            bytes.len()
        );
        for (seq, data) in bytes.chunks(WIRE_CHUNK_BYTES).enumerate() {
            let env = WireEnvelope::<RaftStreamResponse>::Chunk(WireChunk {
                group: id,
                seq: seq as u32,
                last: seq + 1 == last,
                data: data.to_vec(),
            });
            write
                .write_frame(Frame::binary(Payload::from(
                    serialize(&env).expect("a Raft response chunk must serialize"),
                )))
                .await?;
        }
        return Ok(());
    }

    write
        .write_frame(Frame::binary(Payload::Owned(bytes)))
        .await
}

async fn handle_socket(
    state: AppStateExt,
    socket: upgrade::UpgradeFut,
) -> Result<(), fastwebsockets::WebSocketError> {
    let conn_id = next_conn_id();
    let mut ws = socket.await?;
    ws.set_auto_close(true);

    if let Err(err) = HandshakeSecret::server(&mut ws, state.secret_raft.as_bytes()).await {
        error!("Error during WebSocket handshake: {}", err);
        ws.write_frame(Frame::close(1000, b"Invalid Handshake"))
            .await?;
        return Ok(());
    }

    let (tx_write, rx_write) = flume::bounded::<WsWriteMsg>(1);
    let (rx, mut write) = ws.split(tokio::io::split);
    // IMPORTANT: the reader is NOT CANCEL SAFE in v0.8!
    let mut read = FragmentCollectorRead::new(rx);
    // Requests bigger than one socket chunk are reassembled here before the state machine sees them.
    let mut chunks = ChunkAssembler::new();

    task::spawn(async move {
        let mut queue = WriteQueue::new(&rx_write);

        loop {
            select! {
                req = queue.next() => {
                    let Some(req) = req else {
                        break;
                    };
                    match req {
                        WsWriteMsg::Payload(id, bytes) => {
                            if let Err(err) = write_answer(&mut write, bytes, id).await {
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
                            debug!("handle_socket -> server stream break message");
                            break;
                        }
                    }
                }
            }
        }

        debug!("handle_socket -> Raft server WebSocket writer exiting");
        let _ = write.write_frame(Frame::close(1000, b"go away")).await;
    });

    loop {
        let frame = match read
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
            Ok(frame) => frame,
            // A read error ends this connection, and the `while let Ok(..)` shape used to swallow it
            // without a single log line. That is how a refused oversized message stayed invisible:
            // the peer's reader just stopped, and only the write side noticed a dead stream.
            Err(err) => {
                error!("Raft server stream read error: {err:?} - the reader stops");
                break;
            }
        };
        let req = match decode_request(&mut chunks, &frame) {
            Inbound::Request(req) => req,
            Inbound::Nothing => continue,
            Inbound::End => break,
        };

        // Note: This was wrapped inside a `tokio::task` before just in case we would be able
        // to achieve higher throughput. After in depth testing, at least with openraft 0.9, it
        // has no benefit at all to do the extra work. Instead, it is actually a tiny performance
        // penalty if we spawn a task each time - requests are coming in in-order anyway.
        let Some((request_id, payload)) = handle_request(&state, conn_id, req).await else {
            break;
        };

        if let Err(err) = tx_write
            .send_async(WsWriteMsg::Payload(
                request_id,
                serialize(&WireEnvelope::Message(RaftStreamResponse {
                    request_id,
                    payload,
                }))
                .expect("a Raft response must serialize"),
            ))
            .await
        {
            error!(
                "Error forwarding raft response to WebSocket writer: {}",
                err
            );
        }
    }

    // try to close the writer if it should still be running
    let _ = tx_write.send_async(WsWriteMsg::Break).await;

    debug!("handle_socket exiting");

    Ok(())
}

/// Guards the one receive file a Raft group assembles an incoming snapshot in.
///
/// A leader that gives up on an answer sends the snapshot again on a new connection, while the
/// task of the old connection may still write a chunk or install the file. Without the guard, the
/// new transfer would truncate a file that is being read, or both would append to it.
#[derive(Default)]
pub(crate) struct SnapshotReceiver {
    /// The connection whose transfer the receive file belongs to.
    owner: Mutex<Option<u64>>,
}

impl SnapshotReceiver {
    /// Take the receive file for one chunk. The first chunk of a transfer makes its connection the
    /// owner. A later chunk from any other connection belongs to a transfer that was replaced and
    /// is refused, so the leader starts over.
    async fn claim(
        &self,
        conn_id: u64,
        first: bool,
    ) -> Result<MutexGuard<'_, Option<u64>>, std::io::Error> {
        let mut owner = self.owner.lock().await;
        if first {
            *owner = Some(conn_id);
        } else if *owner != Some(conn_id) {
            return Err(std::io::Error::other(
                "this snapshot transfer was replaced by a newer one",
            ));
        }
        Ok(owner)
    }
}

/// A process-wide unique id for one incoming Raft connection.
fn next_conn_id() -> u64 {
    static CONN_ID: AtomicU64 = AtomicU64::new(0);
    CONN_ID.fetch_add(1, Ordering::Relaxed)
}

/// openraft hands the network the snapshot data instead of a payload, so the chunk assembly is
/// ours: every chunk lands in the receive file the state machine reads, and only the last one is
/// handed to the Raft. Earlier chunks get the sender's vote echoed back as an ack.
#[cfg(feature = "sqlite")]
async fn snapshot_chunk_db(
    state: &AppStateExt,
    conn_id: u64,
    req: SnapshotWireRequest,
) -> Result<SnapshotResponse<TypeConfigSqlite>, StreamingError<TypeConfigSqlite>> {
    // Held until the install below has finished: it reads the receive file by path.
    let _receiving = state
        .raft_db
        .snapshot_receiver
        .claim(conn_id, req.first)
        .await
        .map_err(|err| StreamingError::Unreachable(Unreachable::new(&err)))?;
    let (receiver, received_path) =
        receiver_file(&state.raft_db.path_snapshots, SNAPSHOT_RECEIVE_FILE, &req)
            .await
            .map_err(|err| StreamingError::Unreachable(Unreachable::new(&err)))?;

    if !req.last {
        return Ok(SnapshotResponse::new(req.vote.into()));
    }

    let meta = match req.meta.try_into() {
        Ok(meta) => meta,
        Err(err) => {
            error!("A peer sent a snapshot whose membership has a voter with no node: {err}");
            return Err(StreamingError::StorageError(peer_membership_rejected(
                ErrorSubject::Snapshot(None),
                ErrorVerb::Write,
                req.request_id,
                &err,
            )));
        }
    };

    let snapshot = SnapshotOf::<TypeConfigSqlite, LeasedSnapshot> {
        meta,
        snapshot: LeasedSnapshot::from_received_file(receiver, received_path),
    };

    state
        .raft_db
        .raft
        .install_full_snapshot(req.vote.into(), snapshot)
        .await
        .map_err(streaming_from_fatal)
}

#[cfg(feature = "cache")]
async fn snapshot_chunk_cache(
    state: &AppStateExt,
    conn_id: u64,
    req: SnapshotWireRequest,
) -> Result<SnapshotResponse<TypeConfigCache>, StreamingError<TypeConfigCache>> {
    // Held until the install below has finished: it reads the receive file by path.
    let _receiving = state
        .raft_cache
        .snapshot_receiver
        .claim(conn_id, req.first)
        .await
        .map_err(|err| StreamingError::Unreachable(Unreachable::new(&err)))?;
    let (receiver, _) = receiver_file(&state.raft_cache.path_snapshots, "temp~", &req)
        .await
        .map_err(|err| StreamingError::Unreachable(Unreachable::new(&err)))?;

    if !req.last {
        return Ok(SnapshotResponse::new(req.vote.into()));
    }

    // only the `in-memory-snapshots` build wants the data in the handle itself
    #[cfg(not(feature = "in-memory-snapshots"))]
    let data = receiver;
    #[cfg(feature = "in-memory-snapshots")]
    let data = {
        let path = format!("{}/temp~", state.raft_cache.path_snapshots);
        drop(receiver);
        std::io::Cursor::new(
            tokio::fs::read(&path)
                .await
                .map_err(|err| StreamingError::Unreachable(Unreachable::new(&err)))?,
        )
    };

    let meta = match req.meta.try_into() {
        Ok(meta) => meta,
        Err(err) => {
            error!("A peer sent a snapshot whose membership has a voter with no node: {err}");
            return Err(StreamingError::StorageError(peer_membership_rejected(
                ErrorSubject::Snapshot(None),
                ErrorVerb::Write,
                req.request_id,
                &err,
            )));
        }
    };

    let snapshot = SnapshotOf::<TypeConfigCache, _> {
        meta,
        snapshot: data,
    };

    state
        .raft_cache
        .raft
        .install_full_snapshot(req.vote.into(), snapshot)
        .await
        .map_err(streaming_from_fatal)
}

/// Writes one chunk of a peer's snapshot into the receive file and returns the file with its
/// path, because the install side has to know where the bytes live to validate and restore them.
/// `first` truncates on purpose, so a leftover file from a crashed run is never appended to.
async fn receiver_file(
    dir: &str,
    name: &str,
    req: &SnapshotWireRequest,
) -> Result<(tokio::fs::File, String), std::io::Error> {
    use tokio::io::AsyncWriteExt;

    let path = format!("{dir}/{name}");

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!req.first)
        .truncate(req.first)
        .open(&path)
        .await?;

    if !req.data.is_empty() {
        file.write_all(&req.data).await?;
    }

    // the state machine reads this file by path, so everything must be on disk already
    file.flush().await?;

    Ok((file, path))
}

fn streaming_from_fatal<C>(fatal: Fatal<C>) -> StreamingError<C>
where
    C: openraft::RaftTypeConfig,
{
    match fatal {
        Fatal::StorageError(err) => StreamingError::StorageError(err),
        // A stopped or panicked Raft has no streaming-level meaning, so the sender sees a closed
        // replication stream and retries, which is what the old InstallSnapshotError did.
        other => StreamingError::Closed(openraft::errors::ReplicationClosed::new(other)),
    }
}

/// The answer to a message whose payload cannot be built at all. openraft's own constructor refused
/// the membership a peer sent, so nothing was appended and no snapshot was installed, and the peer
/// is the one told. A refusal a peer sent never stops the node that received it.
fn peer_membership_rejected<C>(
    subject: ErrorSubject<C>,
    verb: ErrorVerb,
    request_id: usize,
    err: &NodeNotFound<u64>,
) -> StorageError<C>
where
    C: openraft::RaftTypeConfig,
{
    StorageError::new(
        subject,
        verb,
        C::ErrorSource::from_string(format!(
            "request {request_id} carried a membership whose voter {} has no node",
            err.node_id
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::{RequestKind, SnapshotReceiver};
    use std::time::Duration;

    /// A retried transfer must not touch the receive file while the previous one still uses it,
    /// and what is left of the previous one must not write into the file of the new one.
    #[tokio::test]
    async fn a_retried_snapshot_waits_for_the_running_install_and_replaces_it() {
        let receiver = SnapshotReceiver::default();

        drop(receiver.claim(1, true).await.unwrap());
        let installing = receiver.claim(1, false).await.unwrap();

        let retry = tokio::time::timeout(Duration::from_millis(50), receiver.claim(2, true)).await;
        assert!(
            retry.is_err(),
            "the retry got the file during a running install"
        );

        drop(installing);
        drop(receiver.claim(2, true).await.unwrap());
        assert!(
            receiver.claim(1, false).await.is_err(),
            "a chunk of the replaced transfer was accepted"
        );
        assert!(receiver.claim(2, false).await.is_ok());
    }

    /// Every kind, in every build.
    fn all_kinds() -> Vec<RequestKind> {
        [
            RequestKind::AppendDB,
            RequestKind::VoteDB,
            RequestKind::SnapshotDB,
            RequestKind::TransferLeaderDB,
            RequestKind::AppendCache,
            RequestKind::VoteCache,
            RequestKind::SnapshotCache,
            RequestKind::TransferLeaderCache,
        ]
        .to_vec()
    }

    /// The reorder buffer stores the code, and a stall report decodes it again. A code that maps to
    /// the wrong kind would name the wrong request in the report.
    #[test]
    fn every_kind_round_trips_through_its_code() {
        let kinds = all_kinds();
        let codes: Vec<u8> = kinds.iter().map(|kind| *kind as u8).collect();
        let mut sorted = codes.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            codes.len(),
            "two kinds share a code: {codes:?}"
        );

        for kind in kinds {
            let code = kind as u8;
            assert_eq!(
                RequestKind::from_code(code),
                Some(kind),
                "code {code} does not decode {kind:?}"
            );
        }

        assert_eq!(
            RequestKind::from_code(200),
            None,
            "a code no kind uses decoded a kind"
        );
    }

    /// The stall report prints the variant name, which is what an operator reads in a log.
    #[test]
    fn kinds_print_their_names() {
        for kind in all_kinds() {
            let name = format!("{kind:?}");
            assert!(
                name.starts_with("Append")
                    || name.starts_with("Vote")
                    || name.starts_with("Snapshot")
                    || name.starts_with("TransferLeader"),
                "kind {kind:?} printed {name}"
            );
            assert!(
                name.len() <= 19,
                "the stall report budget assumes a name of at most 19 bytes, {name} is {}",
                name.len()
            );
        }
    }
}
