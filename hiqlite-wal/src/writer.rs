use crate::error::Error;
use crate::lockfile::LockFile;
use crate::log_store_impl::{deserialize, serialize};
use crate::metadata::Metadata;
use crate::reader::LogReadMemo;
use crate::wal::WalFileSet;
use std::fmt::{Debug, Formatter};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use std::{io, thread};
use thread_priority::ThreadPriority;
use tokio::sync::oneshot;
use tokio::time::Interval;
use tokio::{task, time};
use tracing::{debug, error, warn};

pub enum Action {
    Append {
        rx: flume::Receiver<Option<(u64, Vec<u8>)>>,
        callback: Box<dyn FnOnce(Result<(), io::Error>) + Send>,
        ack: oneshot::Sender<Result<(), Error>>,
    },
    Remove {
        from: u64,
        until: u64,
        last_log: Option<Vec<u8>>,
        ack: oneshot::Sender<Result<(), Error>>,
    },
    Vote {
        value: Vec<u8>,
        ack: oneshot::Sender<Result<(), Error>>,
    },
    Sync,
    Shutdown(oneshot::Sender<()>),
}

impl Debug for Action {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Action::Append { .. } => write!(f, "Action::Append"),
            Action::Remove { .. } => write!(f, "Action::Remove"),
            Action::Vote { .. } => write!(f, "Action::Vote"),
            Action::Sync => write!(f, "Action::Sync"),
            Action::Shutdown(_) => write!(f, "Action::Shutdown"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LogSync {
    Immediate,
    ImmediateAsync,
    IntervalMillis(u64),
}

impl core::str::FromStr for LogSync {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "immediate" => Ok(Self::Immediate),
            "immediate_async" => Ok(Self::ImmediateAsync),
            v => {
                if let Some(ms) = v.strip_prefix("interval_") {
                    let Ok(ms) = ms.parse::<u64>() else {
                        return Err(Error::Generic(
                            format!(
                                "Invalid value for log_sync interval, cannot parse as u64: {v}"
                            )
                            .into(),
                        ));
                    };
                    Ok(Self::IntervalMillis(ms))
                } else {
                    Err(Error::Generic(
                        format!("Cannot parse LogSync - invalid value: {v}").into(),
                    ))
                }
            }
        }
    }
}

///
/// # Errors
///
/// [`Error::IO`] for the WAL files and the mmap of the repair path, [`Error::Integrity`]
/// for a file set that does not pass its integrity check, [`Error::Decode`] and
/// [`Error::Encode`] for the log entries that repair reads and writes, and
/// [`Error::Generic`] when the meta data cannot be locked.
///
/// # Panics
///
/// In the repair path for a missing `last_purged_log_id`: it reads the first log entry of
/// the front WAL file and panics when that file holds none.
#[allow(clippy::type_complexity)]
pub fn spawn(
    base_path: String,
    lockfile: LockFile,
    sync: LogSync,
    wal_size: u32,
    wal_deep_integrity_check: bool,
    meta: Arc<RwLock<Metadata>>,
    committed: Arc<RwLock<Option<Vec<u8>>>>,
) -> Result<
    (
        flume::Sender<Action>,
        flume::Receiver<()>,
        Arc<RwLock<WalFileSet>>,
    ),
    Error,
> {
    let mut set = WalFileSet::read(base_path, wal_size)?;
    // The purge frontier is the lowest log id the log store may end up behind, and it bounds the
    // rollback the deep integrity check can do.
    let last_purged_index = meta
        .read()?
        .last_purged_log_id
        .as_ref()
        .map(|bytes| {
            let id: openraft::LogId<openraft::impls::leader_id_adv::LeaderId<u64, u64>> =
                deserialize(bytes)?;
            Ok::<_, Error>(id.index)
        })
        .transpose()?;
    let mut buf = Vec::with_capacity(32);
    set.check_integrity(&mut buf, wal_deep_integrity_check, last_purged_index)?;
    if set.files.is_empty() {
        buf.clear();
        set.add_file(wal_size, &mut buf, None)?;
    }
    // The WAL header is the durable home of the `committed` pointer, so the value the node
    // recovers at startup is the one the newest file published last.
    let seeded = set
        .files
        .back()
        .map(|f| f.committed.clone())
        .unwrap_or_default();
    *committed
        .write()
        .map_err(|err| Error::Generic(format!("committed lock poisoned: {err}").into()))? = seeded;
    let wal_locked = Arc::new(RwLock::new(set.clone_no_map()));

    // TODO remove with version > 0.14
    // This is a fix for a bug from previous versions. Can be removed in later ones,
    // it would be safe to do probably around version >= 0.13.
    if meta.read()?.last_purged_log_id.is_none()
        && let Some(front) = set.files.front_mut()
        && front.wal_no > 1
        && front.id_from > 2
    {
        warn!("Trying to fix bad LogState for `last_purged_logid`");
        let mut buf = Vec::with_capacity(16);
        let mut memo: Option<LogReadMemo> = None;
        front.mmap()?;
        front.read_logs(front.id_from, front.id_until, &mut memo, &mut buf)?;
        let (_, bytes) = buf.first().unwrap();
        let log: openraft::LogId<openraft::impls::leader_id_adv::LeaderId<u64, u64>> =
            deserialize(bytes)?;
        let log_id = openraft::LogId {
            leader_id: log.leader_id,
            index: log.index - 1,
        };
        front.mmap_drop();

        meta.write()?.last_purged_log_id = Some(serialize(&log_id)?);
        Metadata::write(&meta, &set.base_path)?;
    }

    let (tx, rx) = flume::bounded::<Action>(1);
    let (done, closed) = flume::bounded::<()>(0);
    let wal = wal_locked.clone();
    let snc = sync;
    let shared = Shared { meta, committed };
    thread::spawn(move || {
        // dropped after `rx`, also on a panic: whoever waits on an answer from the writer
        // watches `closed`, because an action still queued in `rx` is never answered
        let _done = done;
        let rx = rx;
        if let Err(err) = run(lockfile, &shared, &wal, set, &rx, &snc, wal_size) {
            error!("WAL writer stopped with an error: {err}");
        }
    });

    if let LogSync::IntervalMillis(millis) = &sync {
        let interval = time::interval(Duration::from_millis(*millis));
        spawn_syncer(tx.clone(), interval);
    }

    Ok((tx, closed, wal_locked))
}

/// Copies the in-memory `committed` pointer into the active file's header fields.
///
/// The header bytes themselves are written by the caller's `update_header`, which runs inside the
/// WAL flush that is happening anyway. The pointer is durable only as a passenger of that flush,
/// so publishing it costs no extra write and no extra fsync.
fn publish_committed(wal: &mut WalFileSet, committed: &Arc<RwLock<Option<Vec<u8>>>>) {
    let value = committed.read().unwrap().clone();
    wal.active().committed = value;
}

/// Flush the active WAL file so that everything written to it is on disk.
///
/// `flush_async` only starts the writeback and returns, so a WAL flushed that way
/// is not known to be on disk. Only a flush that returns may clear `is_dirty`.
fn flush_blocking(
    wal: &mut WalFileSet,
    buf: &mut Vec<u8>,
    is_dirty: &mut bool,
    committed: &Arc<RwLock<Option<Vec<u8>>>>,
) -> Result<(), Error> {
    if !*is_dirty {
        return Ok(());
    }

    publish_committed(wal, committed);
    let active = wal.active();
    buf.clear();
    active.update_header(buf)?;
    active.flush()?;
    *is_dirty = false;

    Ok(())
}

fn spawn_syncer(tx_writer: flume::Sender<Action>, mut interval: Interval) {
    task::spawn(async move {
        loop {
            interval.tick().await;
            if tx_writer.send_async(Action::Sync).await.is_err() {
                debug!("Error sending ActionWrite::Sync to LogStoreWriter - exiting");
                break;
            }
        }
    });
}

/// The startup state the writer thread works against, shared with the store: the Raft metadata
/// and the in-memory `committed` pointer.
struct Shared {
    meta: Arc<RwLock<Metadata>>,
    committed: Arc<RwLock<Option<Vec<u8>>>>,
}

impl Shared {
    /// Applies `update` to the in-memory metadata and writes it to disk.
    fn write_meta(&self, base_path: &str, update: impl FnOnce(&mut Metadata)) -> Result<(), Error> {
        update(&mut *self.meta.write()?);
        Metadata::write(&self.meta, base_path)
    }
}

/// There are a lot of `unwrap()`s in this task. The reason is simply, if most of these fail, it can
/// only be because of a non-recoverable error anyway and the application should crash, so that
/// the next health check can restart it.
///
/// Everything related to locking and memory mapping is being `unwrap()`ped. If anything fails in
/// this regard, it's either a physical storage or OS issue and this code an do nothing about it.
fn run(
    lockfile: LockFile,
    shared: &Shared,
    wal_locked: &Arc<RwLock<WalFileSet>>,
    mut wal: WalFileSet,
    rx: &flume::Receiver<Action>,
    sync: &LogSync,
    wal_size: u32,
) -> Result<(), Error> {
    let _ = ThreadPriority::Max.set_for_current();

    let mut is_dirty = false;
    let mut shutdown_ack: Option<oneshot::Sender<()>> = None;

    // openraft will read chunks of 64 logs for bigger tasks
    let mut buf: Vec<u8> = Vec::with_capacity(64);
    let mut buf_logs: Vec<(u64, Vec<u8>)> = Vec::with_capacity(1);

    wal.active().mmap_mut()?;

    while let Ok(action) = rx.recv() {
        match action {
            Action::Append { rx, callback, ack } => {
                debug!("WAL Writer - Action::Append");

                let mut res = Ok(());
                // A batch whose entry sender is dropped before its `None` end marker holds an
                // unknown number of entries. A later append could continue it with a gap or an
                // overlap, so the writer stops after answering it.
                let mut truncated = false;
                let mut roll_over_err = None;
                {
                    let mut active = wal.active();

                    loop {
                        let (id, bytes) = match rx.recv() {
                            Ok(Some(entry)) => entry,
                            Ok(None) => break,
                            Err(_) => {
                                res = Err(Error::Internal(
                                    "append batch ended without its end marker - the entry \
                                    sender was dropped"
                                        .into(),
                                ));
                                truncated = true;
                                break;
                            }
                        };
                        // read from the active file: a roll_over can hand over a header of a
                        // different version, and with it a different usable size
                        let data_len_limit = active.max_data_len(wal_size);
                        if bytes.len() > data_len_limit {
                            // A single raft entry cannot span WAL files. By default an
                            // oversized entry is a non-recoverable setup issue (it needs a
                            // config change with a full restart, or code changes), so the
                            // writer panics. With the `oversized-entry-error` feature the
                            // append instead fails with `Error::WalSizeExceeded` and the
                            // writer keeps serving subsequent requests. With the default
                            // `wal_size` of 2MB this is easily reached by a single large
                            // INSERT, transaction or batch.
                            #[cfg(feature = "oversized-entry-error")]
                            {
                                res = Err(Error::WalSizeExceeded(
                                    format!(
                                        "`data` length must not exceed `wal_size` -> data \
                                        length is {} vs wal_size (without header) is \
                                        {data_len_limit}",
                                        bytes.len(),
                                    )
                                    .into(),
                                ));
                                break;
                            }
                            #[cfg(not(feature = "oversized-entry-error"))]
                            {
                                panic!(
                                    "`data` length must not exceed `wal_size` -> data length \
                                    is {} vs wal_size (without header) is {data_len_limit}",
                                    bytes.len(),
                                );
                            }
                        }

                        if !active.has_space(bytes.len() as u32) {
                            buf.clear();
                            // publish first: `roll_over` seals the current file and carries its
                            // header values, including `committed`, into the new file
                            publish_committed(&mut wal, &shared.committed);
                            if let Err(err) = wal.roll_over(wal_size, &mut buf) {
                                roll_over_err = Some(err);
                                break;
                            }
                            {
                                let mut lock = wal_locked.write().unwrap();
                                lock.active = wal.active;
                                lock.clone_files_from_no_mmap(&wal.files);
                            }
                            active = wal.active();
                        }

                        buf.clear();
                        if let Err(err) = active.append_log(id, &bytes, &mut buf) {
                            res = Err(err);
                            break;
                        }
                        debug_assert_eq!(
                            active.id_until, id,
                            "active.id_until and id don't match: {} != {id}",
                            active.id_until
                        );
                    }
                }

                if let Some(err) = roll_over_err {
                    // The WAL file set is left half rolled over, so not even the exit path may
                    // touch it any more.
                    error!("Rolling over to a new WAL file failed - stopping writer: {err}");
                    callback(Err(io::Error::other(err.to_string())));
                    let _ = ack.send(Err(err));
                    return Err(Error::Internal(
                        "rolling over to a new WAL file failed".into(),
                    ));
                }

                {
                    let mut lock = wal_locked.write().unwrap();
                    debug_assert_eq!(lock.active, wal.active);
                    lock.active().clone_from_no_mmap(wal.active());
                }

                let mut res_cb = match &res {
                    Ok(()) => Ok(()),
                    Err(err) => Err(io::Error::other(err.to_string())),
                };
                if truncated {
                    error!("Incomplete WAL append batch - stopping writer");
                    let _ = ack.send(res);
                    callback(res_cb);
                    break;
                }
                // We want to ack before flush for throughput. If anything goes wrong during flush,
                // the openraft callback will get notified about it.
                if ack.send(res).is_err() {
                    // this should usually not happen, but it may during an incorrect shutdown.
                    // A closed ack channel means the log store owner is gone, so we must not
                    // serve any further request; the exit path below flushes what was appended.
                    error!("WAL writer ack channel closed after append - stopping writer");
                    break;
                }

                // The WAL now holds bytes that are not known to be on disk, and only a
                // blocking flush can clear that state again. `flush_async` merely starts the
                // writeback, which is why `Action::Remove` and `Action::Vote` below still flush.
                is_dirty = true;
                match &sync {
                    LogSync::Immediate => {
                        if let Err(err) =
                            flush_blocking(&mut wal, &mut buf, &mut is_dirty, &shared.committed)
                        {
                            // If an immediate flush fails, we want to stop for data consistency.
                            error!(
                                "Error during immediate WAL file sync. Stopping Writer to preserve \
                                data consistency. {err:?}"
                            );
                            callback(Err(io::Error::other(err.to_string())));
                            break;
                        }
                    }
                    LogSync::ImmediateAsync => {
                        if let Err(err) = wal.active().flush_async() {
                            res_cb = Err(io::Error::other(err.to_string()));
                        }
                    }
                    LogSync::IntervalMillis(_) => {
                        // flushes from ticker task
                    }
                }

                // openraft takes this callback as "these entries are on disk" and commits on
                // a quorum of such acks. Only `Immediate` upholds that here: the async levels
                // deliberately ack first and trade the writeback window for throughput.
                // TODO check openraft how we should behave in this scenario. I guess, as
                //  long as we don't callback(), the Raft will fully block. -> verify + double-check
                //  Do we need to callback() when this batch is processed apart from the result, or
                //  only ever if it fully succeeded?
                callback(res_cb);

                // Roll WAL pre-emptively if only very few space is left at this point, because
                // if we just wrote some chunks, me probably have a very short break now until the
                // next request comes in.
                //
                // TODO fixed 4kB -> make configurable?
                if wal.active().space_left() < 4 * 1024 {
                    buf.clear();
                    publish_committed(&mut wal, &shared.committed);
                    wal.roll_over(wal_size, &mut buf)?;
                    {
                        let mut lock = wal_locked.write().unwrap();
                        lock.active = wal.active;
                        lock.clone_files_from_no_mmap(&wal.files);
                    }
                }
            }
            Action::Remove {
                from,
                until,
                last_log,
                ack,
            } => {
                debug!(
                    "WAL Writer - Action::Remove from {from} until {until} / \
                    last_log: {last_log:?}\n{wal:?}"
                );

                // Before removing any logs, make sure that all in-memory buffers are flushed. If
                // at least headers and metadata are not up to date, and a crash happens in the
                // middle of removing logs, we could end up with a hole between Snapshot and latest
                // existing Raft Log, which must never happen.
                //
                // The flush has to block. `flush_async` only starts the writeback and returns,
                // so a crash during the removal below can still land after the deletions and
                // before the header reaches disk, which is the hole this guards against.
                if let Err(err) =
                    flush_blocking(&mut wal, &mut buf, &mut is_dirty, &shared.committed)
                {
                    if ack.send(Err(err)).is_err() {
                        error!(
                            "WAL writer ack channel closed after removal flush - stopping writer"
                        );
                        break;
                    }
                    continue;
                }

                // Persist the purge frontier before deleting (too low = hole into deleted files;
                // too high = extra files). Revert it again if the deletion fails below.
                let previous_purged = shared.meta.read()?.last_purged_log_id.clone();
                let persist_purged = last_log.is_some();
                if persist_purged
                    && let Err(err) = shared.write_meta(&wal.base_path, |meta| {
                        meta.last_purged_log_id = last_log;
                    })
                {
                    // nothing is deleted yet, and a frontier that is too high only leaves
                    // extra files behind
                    error!("Persisting the purge frontier failed - stopping writer: {err}");
                    let _ = ack.send(Err(err));
                    break;
                }

                buf.clear();
                buf_logs.clear();
                match wal.shift_delete_logs(from, until, wal_size, &mut buf, &mut buf_logs) {
                    Ok(()) => {
                        {
                            let mut lock = wal_locked.write().unwrap();
                            lock.active = wal.active;
                            lock.clone_files_from_no_mmap(&wal.files);
                        }
                        if ack.send(Ok(())).is_err() {
                            error!("WAL writer ack channel closed after removal - stopping writer");
                            break;
                        }
                    }
                    Err(err) => {
                        if persist_purged {
                            // deletion failed: revert the frontier, but still report the error
                            let revert_res = {
                                // `Metadata::write` re-locks the meta, so release the guard first
                                let mut m = shared
                                    .meta
                                    .write()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                m.last_purged_log_id = previous_purged;
                                drop(m);
                                Metadata::write(&shared.meta, &wal.base_path)
                            };
                            if let Err(revert_err) = revert_res {
                                error!(
                                    "Failed to revert last_purged_log_id after log deletion failure: {revert_err}"
                                );
                            }
                        }
                        if ack.send(Err(err)).is_err() {
                            error!(
                                "WAL writer ack channel closed after failed removal - stopping writer"
                            );
                            break;
                        }
                    }
                }
            }
            Action::Vote { value, ack } => {
                debug!("WAL Writer - Action::Vote");

                // Blocking on purpose: clearing `is_dirty` while an msync is still in flight
                // would make the interval ticker skip a WAL that never reached disk.
                if let Err(err) =
                    flush_blocking(&mut wal, &mut buf, &mut is_dirty, &shared.committed)
                {
                    error!("WAL flush before saving the vote failed - stopping writer: {err}");
                    let _ = ack.send(Err(err));
                    break;
                }

                let res = shared.write_meta(&wal.base_path, |meta| meta.vote = Some(value));

                if ack.send(res).is_err() {
                    error!("WAL writer ack channel closed after vote - stopping writer");
                    break;
                }
            }
            Action::Sync => {
                // The ticker is the only flush in `IntervalMillis` mode and no append waits on
                // it, so it blocks: `msync(MS_ASYNC)` starts no writeback on Linux at all.
                flush_blocking(&mut wal, &mut buf, &mut is_dirty, &shared.committed)?;
            }
            Action::Shutdown(ack) => {
                debug!("Raft logs store writer is being shut down");
                shutdown_ack = Some(ack);
                break;
            }
        }
    }

    debug!("Logs Writer exiting");

    publish_committed(&mut wal, &shared.committed);
    let active = wal.active();
    buf.clear();
    active.update_header(&mut buf)?;
    active.flush()?;
    Metadata::write(&shared.meta, &wal.base_path)?;

    drop(wal.files);
    // drop the lockfile before trying to remove it to unlock it
    drop(lockfile);
    LockFile::remove(&wal.base_path).expect("LockFile removal failed");

    if let Some(ack) = shutdown_ack {
        let _ = ack.send(());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "oversized-entry-error")]
    fn append(tx: &flume::Sender<Action>, id: u64, bytes: Vec<u8>) -> Result<(), Error> {
        let (ack_tx, ack_rx) = oneshot::channel();
        let (entry_tx, entry_rx) = flume::bounded(1);
        tx.send(Action::Append {
            rx: entry_rx,
            callback: Box::new(|_| {}),
            ack: ack_tx,
        })
        .unwrap();
        entry_tx.send(Some((id, bytes))).unwrap();
        entry_tx.send(None).unwrap();
        ack_rx.blocking_recv().unwrap()
    }

    #[cfg(feature = "oversized-entry-error")]
    #[test]
    fn oversized_entry_errors_without_killing_writer() {
        let base = "test_data/oversized_entry".to_string();
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let lockfile = LockFile::create(&base).unwrap();
        lockfile.lock().unwrap();
        let meta = Arc::new(RwLock::new(Metadata::read_or_create(&base).unwrap()));

        let (tx, _closed, _wal) = spawn(
            base.clone(),
            lockfile,
            LogSync::Immediate,
            64 * 1024,
            false,
            meta.clone(),
            Arc::new(RwLock::new(None)),
        )
        .unwrap();

        // an entry larger than the whole WAL file must error, not panic the writer
        let res = append(&tx, 1, vec![0u8; 70 * 1024]);
        assert!(res.is_err(), "oversized entry must error, got {res:?}");

        // the writer must still be alive and accept a normal append afterwards
        let res = append(&tx, 2, b"ok".to_vec());
        assert!(res.is_ok(), "writer must survive: {res:?}");

        // graceful shutdown (removes the lockfile)
        let (ack_tx, ack_rx) = oneshot::channel();
        tx.send(Action::Shutdown(ack_tx)).unwrap();
        ack_rx.blocking_recv().unwrap();
    }

    /// Readers serve entries from the shared WAL file set, so the append callback, which tells
    /// openraft the entries are stored, must only fire once the shared set holds them.
    #[test]
    fn append_callback_fires_after_the_shared_wal_is_updated() {
        let base = "test_data/append_callback_order".to_string();
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let lockfile = LockFile::create(&base).unwrap();
        lockfile.lock().unwrap();
        let meta = Arc::new(RwLock::new(Metadata::read_or_create(&base).unwrap()));
        let (tx, _closed, wal) = spawn(
            base.clone(),
            lockfile,
            LogSync::Immediate,
            64 * 1024,
            false,
            meta,
            Arc::new(RwLock::new(None)),
        )
        .unwrap();

        let (ack_tx, ack_rx) = oneshot::channel();
        let (entry_tx, entry_rx) = flume::bounded(1);
        let (cb_tx, cb_rx) = std::sync::mpsc::channel();
        tx.send(Action::Append {
            rx: entry_rx,
            callback: Box::new(move |res| {
                let id_until = wal.write().unwrap().active().id_until;
                cb_tx.send((res.is_ok(), id_until)).unwrap();
            }),
            ack: ack_tx,
        })
        .unwrap();
        entry_tx.send(Some((1, b"entry".to_vec()))).unwrap();
        entry_tx.send(None).unwrap();
        ack_rx.blocking_recv().unwrap().unwrap();

        let (ok, id_until) = cb_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert!(ok);
        assert_eq!(
            id_until, 1,
            "the callback fired before the shared WAL was updated"
        );
    }

    #[cfg(not(feature = "oversized-entry-error"))]
    #[test]
    fn oversized_entry_panics_and_kills_writer() {
        let base = "test_data/oversized_entry_panic".to_string();
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let lockfile = LockFile::create(&base).unwrap();
        lockfile.lock().unwrap();
        let meta = Arc::new(RwLock::new(Metadata::read_or_create(&base).unwrap()));

        let (tx, _closed, _wal) = spawn(
            base.clone(),
            lockfile,
            LogSync::Immediate,
            64 * 1024,
            false,
            meta.clone(),
            Arc::new(RwLock::new(None)),
        )
        .unwrap();

        let send_append = |id: u64, bytes: Vec<u8>| {
            let (ack_tx, ack_rx) = oneshot::channel();
            let (entry_tx, entry_rx) = flume::bounded(1);
            // The writer thread may already be dead, so every send can fail and is ignored;
            // the assertion is that the append is never acked.
            let _ = tx.send(Action::Append {
                rx: entry_rx,
                callback: Box::new(|_| ()),
                ack: ack_tx,
            });
            let _ = entry_tx.send(Some((id, bytes)));
            let _ = entry_tx.send(None);
            ack_rx
        };

        // an oversized entry panics the writer thread by default; the append is never acked
        let mut ack = send_append(1, vec![0u8; 70 * 1024]);
        assert!(
            !recv_with_timeout(&mut ack),
            "oversized entry must panic the writer (no ack)"
        );

        // the writer thread is dead: a subsequent append is never acked either
        let mut ack = send_append(2, b"ok".to_vec());
        assert!(
            !recv_with_timeout(&mut ack),
            "writer must be dead after the panic"
        );
    }

    #[cfg(not(feature = "oversized-entry-error"))]
    fn recv_with_timeout(ack: &mut tokio::sync::oneshot::Receiver<Result<(), Error>>) -> bool {
        for _ in 0..10 {
            if ack.try_recv().is_ok() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }
}
