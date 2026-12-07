//! The incremental snapshot builder: it rebuilds the node's single snapshot from the Raft log.
//!
//! A build never touches the live database. It takes the latest snapshot file, fetches the log
//! window between the boundary recorded inside that file and the position the writer has
//! acknowledged, replays the window one entry per transaction, and vacuums the file. The live
//! database is the source of the log, never of the snapshot.
//!
//! Two modes, chosen by `NodeConfig::snapshot_in_place`:
//!
//! - In place, the default: the latest snapshot file is rebuilt where it lies. A streaming send on
//!   that file blocks for the duration of the build, which is the right trade-off for big
//!   databases that must not pay for a second copy.
//! - Fresh copy: the latest snapshot is copied to a new file first and the rebuild runs on the
//!   copy, so sends keep streaming the old file unblocked. It costs double the storage for the
//!   duration of the build.
//!
//! A node without a snapshot yet builds from zero: a fresh file and a replay of the whole log from
//! index 1, which is exactly the state a fresh node's log holds, migrations included.
//!
//! Builds, snapshot installs and the streaming lease of a snapshot file serialize on two locks. An
//! in-memory [`RwLock`], shared with the state machine, guards every mutation of the snapshots
//! folder, so no two folder mutations interleave. A per-file `flock` is the streaming lease: it
//! keeps a file a peer is reading from being mutated underneath it, and an in-place build takes it
//! exclusively for the duration of its mutation.

use crate::dto::DtoEntryCodec;
use crate::helpers::deserialize_serde;
use crate::store::state_machine::sqlite::TypeConfigSqlite;
use crate::store::state_machine::sqlite::state_machine::{
    self, Params, QueryWrite, StateMachineData, StateMachineSqlite,
};
use crate::store::state_machine::sqlite::transaction_env::{
    TransactionEnv, TransactionParamContext,
};
use crate::store::state_machine::sqlite::writer::{self, SnapshotRequest, WriterRequest};
use hiqlite_wal::LogStoreReader;
use openraft::RaftSnapshotBuilder;
use openraft::storage::{RaftLogReader, Snapshot};
use openraft::type_config::alias::{EntryOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use rusqlite::Transaction;
use rusqlite::types::Value;
use std::fs::File as StdFile;
use std::io;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{RwLock, oneshot};
use tokio::{fs, task};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Log entries fetched and replayed per log-store read.
const FETCH_CHUNK: u64 = 2048;

/// How many log chunks the inline fetch may keep in flight on the channel to the replay task. The
/// replay (one transaction per entry) is far slower than the fetch (one log-store read), so this
/// only needs enough slack to keep the reader from idling between chunks, and it is what bounds the
/// memory the streaming window can occupy.
const FETCH_CHANNEL_CHUNKS: usize = 2;

/// The stable file name of the classic `VACUUM` twin that the `__test-double-snapshots` feature
/// publishes next to the incremental snapshot, so the integration test can compare them byte for
/// byte. It is not a UUID, so no snapshot lookup ever picks it up.
#[cfg(feature = "__test-double-snapshots")]
const TWIN_SNAPSHOT_NAME: &str = "test_snapshot_vacuum_main";

/// Errors of an incremental build, told apart by what they mean.
#[derive(Debug)]
enum BuildError {
    /// The log window behind the snapshot is not fully in the log store. This never happens while
    /// the purge stays snapshot-driven; it is a loud failure rather than a partial snapshot.
    LogWindow(String),
    /// A plain I/O failure of the build itself; the file is untouched or transaction-rolled-back.
    Io(String),
}

impl From<io::Error> for BuildError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LogWindow(reason) => write!(f, "log window unusable: {reason}"),
            Self::Io(reason) => write!(f, "incremental build I/O: {reason}"),
        }
    }
}

/// How a snapshot rebuild replays the Raft log window that is missing behind the snapshot.
///
/// `InPlace` (the default) mutates the existing snapshot file directly, so the node never holds
/// more than one snapshot file.  While the rebuild mutates the file it holds an exclusive lock on
/// it, so a snapshot that a peer is about to receive waits the seconds the rebuild takes, and then
/// streams the fresh file.
///
/// `FreshCopy` rebuilds on a copy: the current snapshot file is copied to a new file first and the
/// replay runs on that copy.  A file that may be streamed to a peer is never touched, so no send
/// ever waits, but the node holds two snapshot files for the duration of the rebuild - double the
/// snapshot storage, plus the cost of copying the file.
///
/// In place is the default because the rebuild is crash-safe by construction and the wait a send
/// takes is short.  Pick `FreshCopy` when snapshots must keep streaming while rebuilds run and the
/// extra storage is affordable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotBuildMode {
    /// Rebuild the latest snapshot in place, mutating the existing file directly.
    InPlace,
    /// Rebuild on a fresh copy of the latest snapshot, leaving the original untouched.
    FreshCopy,
}

impl From<bool> for SnapshotBuildMode {
    // The mapping of the `snapshot_in_place` config bool: `true` rebuilds in place, `false` on a
    // fresh copy.
    fn from(snapshot_in_place: bool) -> Self {
        if snapshot_in_place {
            Self::InPlace
        } else {
            Self::FreshCopy
        }
    }
}

#[derive(Debug, Clone)]
pub struct SQLiteSnapshotBuilder {
    #[cfg(feature = "backup")]
    pub path_backups: String,
    pub path_snapshots: String,
    pub write_tx: flume::Sender<WriterRequest>,
    /// Handle to the log store reader: the missing log window of a build is fetched through it,
    /// never from the live database.
    pub log_reader: LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>,
    /// How to rebuild the latest snapshot: in place (the default, and the right trade-off for big
    /// databases) or on a fresh copy first (keeps sends unblocked, costs double the storage for
    /// the duration of the build).
    pub snapshot_in_place: SnapshotBuildMode,
    /// The in-memory folder lock, shared with the state machine: an in-place build, a fresh build's
    /// publish and a snapshot install serialize on it, so no two folder mutations interleave.
    pub snapshot_lock: Arc<RwLock<()>>,
}

impl RaftSnapshotBuilder<TypeConfigSqlite> for SQLiteSnapshotBuilder {
    type SnapshotData = tokio::fs::File;

    #[tracing::instrument(level = "trace", skip(self))]
    async fn build_snapshot(
        &mut self,
    ) -> Result<SnapshotOf<TypeConfigSqlite, Self::SnapshotData>, io::Error> {
        #[cfg(feature = "backup")]
        {
            // A pending restore file is debris of a restore that never completed; clearing it at
            // build start is the cleanup the old snapshot cleanup task used to do.
            let restore_path = format!("{}/{}", self.path_backups, crate::backup::BACKUP_DB_NAME);
            let _ = fs::remove_file(&restore_path).await;
        }

        // The boundary to rebuild up to: the writer's write-acknowledged apply position. Everything
        // after it is not committed to the Raft log, so a build never reaches past it.
        let ack_meta = self.ack_boundary().await?;

        // One folder mutation at a time. The guard is taken on a clone of the lock so it borrows a
        // local, not `self`, and the build below can still take `&mut self`.
        let folder_lock = self.snapshot_lock.clone();
        let _folder = folder_lock.write().await;

        Self::sweep(&self.path_snapshots).await;
        let latest = Self::latest_snapshot(&self.path_snapshots).await;

        let built = if self.snapshot_in_place == SnapshotBuildMode::InPlace {
            match latest {
                Some(name) => self.build_in_place(&name, &ack_meta).await,
                None => self.build_fresh(None, &ack_meta).await,
            }
        } else {
            self.build_fresh(latest.as_ref(), &ack_meta).await
        };
        let built = built.map_err(|err| io::Error::other(err.to_string()))?;

        // Test-only twin: a classic `VACUUM` snapshot next to the incremental one, under a stable
        // name, so the integration test can compare the two byte for byte.
        #[cfg(feature = "__test-double-snapshots")]
        self.publish_twin().await?;

        Ok(built)
    }
}

impl SQLiteSnapshotBuilder {
    // ---- the snapshots folder: lookup, cleanup and the streaming lease ----

    /// Returns the file name (a UUID v7) of the node's single latest snapshot, or `None`.
    pub(crate) async fn latest_snapshot(path_snapshots: &str) -> Option<String> {
        let mut list = match tokio::fs::read_dir(path_snapshots).await {
            Ok(list) => list,
            Err(err) => {
                warn!("Error reading snapshots dir: {err:?}");
                return None;
            }
        };

        let mut snapshot_id: Option<Uuid> = None;
        loop {
            let entry = match list.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    warn!("Error reading directory entries: {err:?}");
                    break;
                }
            };
            let name = entry.file_name();
            let name = name.to_str().unwrap_or("UNKNOWN");
            let Ok(id) = Uuid::parse_str(name) else {
                continue;
            };
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            if meta.is_dir() {
                warn!("Invalid folder in snapshots dir: {name}");
                continue;
            }
            if snapshot_id.is_none_or(|curr| id > curr) {
                snapshot_id = Some(id);
            }
        }

        snapshot_id.map(|id| id.to_string())
    }

    /// Removes debris a crashed operation left in the snapshot folder: the `temp` file of an
    /// aborted install and the staged `.tmp` of an aborted build or publish. A running build holds
    /// the folder lock, so there is never a live operation to race against.
    pub(crate) async fn sweep(path_snapshots: &str) {
        let mut list = match tokio::fs::read_dir(path_snapshots).await {
            Ok(list) => list,
            Err(err) => {
                warn!("Error reading snapshots dir for sweep: {err:?}");
                return;
            }
        };

        loop {
            let entry = match list.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    warn!("Error reading directory entries for sweep: {err:?}");
                    break;
                }
            };
            let name = entry.file_name();
            let name = name.to_str().unwrap_or("UNKNOWN");
            let is_uuid = Uuid::parse_str(name).is_ok();
            // A WAL sidecar is not debris: opening the snapshot in read-write mode recovers and
            // deletes it, which is exactly what a crashed build needs.
            let is_wal_sidecar = name.len() > 4 && name[name.len() - 4..] == *"-wal";
            #[cfg(feature = "__test-double-snapshots")]
            let is_twin = name == TWIN_SNAPSHOT_NAME;
            #[cfg(not(feature = "__test-double-snapshots"))]
            let is_twin = false;
            if is_uuid || is_wal_sidecar || is_twin {
                continue;
            }
            info!("Sweeping '{name}' from the snapshots folder");
            if let Err(err) = tokio::fs::remove_file(entry.path()).await {
                error!("Error sweeping '{name}' from snapshots dir: {err}");
            }
        }
    }

    /// Deletes every snapshot file except the one to keep, skipping any that a streaming lease still
    /// holds. A snapshot install and a fresh-copy build both supersede the previous latest and leave
    /// it on disk, so this reaps it once the new file is published.
    pub(crate) async fn delete_old_snapshots(path_snapshots: &str, keep_name: &str) {
        let mut list = match tokio::fs::read_dir(path_snapshots).await {
            Ok(list) => list,
            Err(err) => {
                warn!("Error reading snapshots dir while cleaning up: {err:?}");
                return;
            }
        };

        loop {
            let entry = match list.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    warn!("Error reading directory entries while cleaning up: {err:?}");
                    break;
                }
            };
            let name = entry.file_name();
            let name = name.to_str().unwrap_or("UNKNOWN");
            if name == keep_name || Uuid::parse_str(name).is_err() {
                continue;
            }
            let path = entry.path();
            match Self::remove_unleased_snapshot(&path).await {
                Ok(true) => info!("Removing superseded snapshot {name}"),
                Ok(false) => {
                    info!("Keeping superseded snapshot {name}, a streaming lease still holds it");
                }
                Err(err) => error!("Error removing superseded snapshot {name}: {err}"),
            }
        }
    }

    /// Removes one snapshot file only when no streaming lease holds it. The exclusive try-lock only
    /// succeeds when no shared lease is active, so a file a peer is reading is never unlinked, and
    /// the lock is held across the removal so a lease cannot slip in underneath it. Returns whether
    /// the file was removed, or `false` when a lease kept it in place.
    async fn remove_unleased_snapshot(path: &Path) -> Result<bool, io::Error> {
        let path = path.to_path_buf();
        task::spawn_blocking(move || -> Result<bool, io::Error> {
            let file = std::fs::File::open(&path)?;
            match file.try_lock() {
                Ok(()) => {
                    std::fs::remove_file(&path)?;
                    Ok(true)
                }
                // The lock would block, so a shared streaming lease holds this file. Leave it.
                Err(_) => Ok(false),
            }
        })
        .await
        .map_err(|err| io::Error::other(format!("lock task panicked: {err}")))?
    }

    /// Opens a snapshot file for reading under a shared `flock`, as the streaming lease openraft
    /// receives from `build_snapshot()` and `get_current_snapshot()`.
    ///
    /// While the lease is alive, an in-place build blocks on its exclusive lock, so a file that is
    /// being streamed to a peer is never mutated underneath it.
    pub(crate) async fn publish_lease(path_snapshot: &str) -> Result<tokio::fs::File, io::Error> {
        let path = path_snapshot.to_string();
        let file = task::spawn_blocking(move || {
            let file = std::fs::File::open(&path)?;
            file.lock_shared()?;
            Ok::<std::fs::File, io::Error>(file)
        })
        .await??;

        Ok(tokio::fs::File::from_std(file))
    }

    // ---- build orchestration ----

    /// Takes the write-acknowledged apply position: the only boundary a snapshot build may use,
    /// because everything after it is not committed to the Raft log. The writer persists its
    /// `_metadata` lazily and the build replays against its own file, so the live database is not
    /// touched by a build in any way.
    async fn ack_boundary(&self) -> Result<StateMachineData, io::Error> {
        let (ack, rx) = oneshot::channel();
        self.write_tx
            .send_async(WriterRequest::MetadataRead(ack))
            .await
            .expect("sql writer to always be listening");
        let meta = rx
            .await
            .map_err(|err| io::Error::other(format!("boundary ack dropped: {err}")))?;
        Ok(meta)
    }

    /// Rebuilds the latest snapshot file in place up to `ack`. The exclusive per-file lease is held
    /// for the whole mutation, so a streaming send on this file waits for the build instead of
    /// reading a half-built one.
    async fn build_in_place(
        &mut self,
        name: &str,
        ack: &StateMachineData,
    ) -> Result<SnapshotOf<TypeConfigSqlite, tokio::fs::File>, BuildError> {
        let path = format!("{}/{}", self.path_snapshots, name);

        // The exclusive lease, held across the whole rebuild. It blocks any streaming send on this
        // file, and this build blocks here until an active send is done.
        let lock = Self::lock_exclusive_file(&path).await?;

        let meta = self
            .replay_window(path.clone(), ack, name.to_string())
            .await?;

        // The file is fully rebuilt and consistent; release the exclusive lease before handing the
        // file back under a shared one.
        drop(lock);

        let lease = Self::publish_lease(&path).await?;
        Ok(Self::snapshot_of(lease, meta))
    }

    /// Builds a fresh snapshot: the source snapshot (if any) is copied to a new file first and the
    /// rebuild runs on that copy, so the source keeps serving sends unblocked. Without a source it
    /// builds from zero, replaying the whole log onto a fresh file. The copy is published by an
    /// atomic rename. The build does not delete the superseded source, because that would remove the
    /// only good snapshot before the new one is published to openraft. Removing superseded files is
    /// a cleanup concern.
    async fn build_fresh(
        &mut self,
        source: Option<&String>,
        ack: &StateMachineData,
    ) -> Result<SnapshotOf<TypeConfigSqlite, tokio::fs::File>, BuildError> {
        // The new snapshot gets a UUID name, but the rebuild runs on a temp name that is not a
        // UUID, so no snapshot lookup ever sees the half-built file before its rename publishes it.
        let new_name = Uuid::now_v7().to_string();
        let new_path = format!("{}/{}", self.path_snapshots, new_name);
        let temp_path = format!("{new_path}~");

        if let Some(source_name) = source {
            let source_path = format!("{}/{}", self.path_snapshots, source_name);
            Self::copy_snapshot_file(&source_path, &temp_path).await?;
        }

        let meta = self
            .replay_window(temp_path.clone(), ack, new_name.clone())
            .await?;

        // The rename publishes the copy as the node's latest snapshot in one atomic step.
        tokio::fs::rename(&temp_path, &new_path).await?;
        Self::fsync_dir(&self.path_snapshots).await?;

        let lease = Self::publish_lease(&new_path).await?;
        // The new file is published, so the superseded sources can be reaped now, each one skipped
        // if a streaming lease still holds it.
        Self::delete_old_snapshots(&self.path_snapshots, &new_name).await;
        Ok(Self::snapshot_of(lease, meta))
    }

    /// The test-only twin: asks the writer for a classic `VACUUM INTO` snapshot of the live
    /// database under the stable twin name. The writer publishes it into its own fresh file, so no
    /// lock is involved, and the integration test compares it against the incremental snapshot.
    #[cfg(feature = "__test-double-snapshots")]
    async fn publish_twin(&self) -> Result<(), io::Error> {
        let (ack, rx) = oneshot::channel();
        let req = WriterRequest::Snapshot(SnapshotRequest {
            snapshot_id: Uuid::now_v7(),
            path: format!("{}/{}", self.path_snapshots, TWIN_SNAPSHOT_NAME),
            ack,
        });
        self.write_tx
            .send_async(req)
            .await
            .expect("sql writer to always be listening");
        rx.await
            .map_err(|err| io::Error::other(format!("twin snapshot ack dropped: {err}")))??;
        Ok(())
    }

    /// Opens the build connection on `path`, reads the boundary the file currently carries, streams
    /// the missing log window from the log store and replays it chunk by chunk, then vacuums and
    /// fsyncs the file. It returns the boundary the rebuilt file carries. The caller owns the
    /// per-file lease around the mutation.
    async fn replay_window(
        &mut self,
        path: String,
        ack: &StateMachineData,
        file_name: String,
    ) -> Result<StateMachineData, BuildError> {
        let open_path = path.clone();
        let (mut conn, base_meta) = task::spawn_blocking(move || {
            let mut conn = Self::open_build_conn(&open_path)?;
            let base_meta = Self::read_base_meta(&conn, &open_path)?;
            Ok::<_, BuildError>((conn, base_meta))
        })
        .await
        .map_err(|err| BuildError::Io(format!("build task panicked: {err}")))??;

        // The window between the file's own boundary and the acknowledged position.
        let last_applied = ack.last_applied_log_id;
        let boundary = last_applied.map_or(0, |log_id| log_id.index);
        let from = base_meta
            .last_applied_log_id
            .map_or(1, |log_id| log_id.index + 1);
        if from > boundary {
            // The file is already at or ahead of the acknowledged position: nothing to replay.
            return Ok(base_meta);
        }

        let path_for_sync = path;
        let start_membership = base_meta.last_membership;
        // The boundary the rebuilt file carries: the acknowledged position and membership, and this
        // file as its own snapshot id - a snapshot must never claim another file as its own.
        let final_meta = StateMachineData {
            last_applied_log_id: last_applied,
            last_membership: ack.last_membership.clone(),
            last_snapshot_id: Some(file_name.clone()),
        };

        // The fetch and the replay are two halves joined by a bounded flume channel. The fetch is
        // driven inline on the runtime and pushes each chunk with `send_async`, the replay is one
        // blocking task that pulls with the blocking `recv`, so neither side ever blocks the
        // runtime's executor. The bound keeps the memory footprint at a couple of `FETCH_CHUNK`
        // windows however large the log window is, and a fetch error travels through the channel so
        // the replay fails the build instead of committing a boundary the file never reached.
        let (tx, rx) = flume::bounded::<Result<Vec<EntryOf<TypeConfigSqlite>>, BuildError>>(
            FETCH_CHANNEL_CHUNKS,
        );
        let replay = task::spawn_blocking(move || {
            let mut membership = start_membership;
            let mut entry_count = 0usize;
            // One transaction per log entry, each carrying its own `_metadata` update: the unit of
            // atomicity is one entry, exactly like on the live writer. Chunks are applied as they
            // arrive, so no log window is ever held in memory as a whole.
            loop {
                match rx.recv() {
                    Ok(Ok(chunk)) => {
                        entry_count += chunk.len();
                        Self::apply_chunk(&mut conn, chunk, &mut membership, &file_name)?;
                    }
                    Ok(Err(err)) => return Err(err),
                    Err(flume::RecvError::Disconnected) => break,
                }
            }

            // The window's final boundary commits in a transaction of its own, moving the file's
            // `_metadata` to the acknowledged position. This is what keeps the file correct when
            // the last entries of the window failed their queries: those entries skipped their
            // per-entry boundary write, so without this final commit the file would carry a stale
            // boundary - and openraft, which purges against the snapshot metadata, could drop log
            // entries this file does not actually cover.
            let txn = conn
                .transaction()
                .map_err(|err| io::Error::other(format!("opening boundary transaction: {err}")))?;
            writer::persist_metadata(&txn, &final_meta)
                .map_err(|err| io::Error::other(format!("persisting boundary metadata: {err}")))?;
            txn.commit()
                .map_err(|err| io::Error::other(format!("committing boundary metadata: {err}")))?;

            conn.execute("VACUUM main", ()).map_err(|err| {
                io::Error::other(format!("vacuuming snapshot after replay: {err}"))
            })?;
            if let Err(err) = conn.execute("PRAGMA optimize", []) {
                warn!("Error during 'PRAGMA optimize' on snapshot rebuild: {err}");
            }

            drop(conn);

            // The file itself and its directory entry must be on disk before the build is done.
            StdFile::open(&path_for_sync)?.sync_data()?;
            if let Some(parent) = Path::new(&path_for_sync).parent() {
                StdFile::open(parent)?.sync_data()?;
            }
            Ok::<(StateMachineData, usize), BuildError>((final_meta, entry_count))
        });

        // The fetch loop, driven inline on the runtime. Each chunk is checked for gaps before it is
        // sent, and a read failure or a gap is pushed through the channel so the replay task fails
        // the build rather than committing a boundary the file never reached.
        let mut cursor = from;
        while cursor <= boundary {
            let chunk_end = cursor.saturating_add(FETCH_CHUNK - 1).min(boundary);
            let chunk = match self
                .log_reader
                .try_get_log_entries(cursor..=chunk_end)
                .await
            {
                Ok(chunk) => chunk,
                Err(err) => {
                    let _ = tx
                        .send_async(Err(BuildError::Io(format!(
                            "reading log window {cursor}..={chunk_end} from the log store: {err}"
                        ))))
                        .await;
                    break;
                }
            };

            // A chunk whose first entry is ahead of the requested index is a purged gap: its
            // answer cannot cover the window, and a gap makes an incremental build impossible,
            // so it is a loud failure rather than a partial snapshot.
            if chunk.is_empty() {
                let _ = tx
                    .send_async(Err(BuildError::LogWindow(format!(
                        "log store holds nothing for {cursor}..={chunk_end} while the snapshot \
                         window reaches {boundary}; refusing to build a partial snapshot"
                    ))))
                    .await;
                break;
            }
            if chunk[0].log_id.index != cursor {
                let _ = tx
                    .send_async(Err(BuildError::LogWindow(format!(
                        "log store answers {}..={chunk_end} starting at {}; the log window behind \
                         this snapshot has a gap",
                        cursor, chunk[0].log_id.index
                    ))))
                    .await;
                break;
            }
            let mut expect = cursor;
            let mut gap = None;
            for entry in &chunk {
                if entry.log_id.index != expect {
                    gap = Some(format!(
                        "log window gap at index {expect} (got {})",
                        entry.log_id.index
                    ));
                    break;
                }
                expect += 1;
            }
            if let Some(gap) = gap {
                let _ = tx.send_async(Err(BuildError::LogWindow(gap))).await;
                break;
            }

            // A failed send means the replay task is already gone with its own error.
            if tx.send_async(Ok(chunk)).await.is_err() {
                break;
            }
            cursor = expect;
        }
        // Closing the channel is what tells the replay task the window is fully sent, so it can
        // commit the final boundary. It has to happen before the join, or the replay waits forever.
        drop(tx);

        let (final_meta, entry_count) = replay
            .await
            .map_err(|err| BuildError::Io(format!("build task panicked: {err}")))??;

        info!("Incremental snapshot rebuilt: {entry_count} entries, up to {last_applied:?}");
        Ok(final_meta)
    }

    // ---- the replay machinery ----

    /// The write-connection setup a build runs on the snapshot file: the writer's pragmas, the
    /// panicking guards for non-deterministic functions, and `synchronous=FULL`, because snapshot
    /// durability matters more than the microseconds the writer gains from `OFF`.
    fn open_build_conn(path_snapshot: &str) -> Result<rusqlite::Connection, io::Error> {
        let conn = rusqlite::Connection::open_with_flags(
            path_snapshot,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(|err| io::Error::other(format!("open snapshot for build: {err}")))?;
        // A build connection runs a single window and never needs the writer's statement cache
        // tuning, so rusqlite's default cache capacity is fine here.
        StateMachineSqlite::apply_pragmas(&conn, false, 0).map_err(|err| {
            io::Error::other(format!("apply pragmas on snapshot build conn: {err}"))
        })?;
        StateMachineSqlite::overwrite_non_det_fns(&conn);
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|err| io::Error::other(format!("set synchronous on build conn: {err}")))?;
        Ok(conn)
    }

    /// Reads the boundary a snapshot file currently carries out of its `_metadata` table. A fresh
    /// from-zero file has no `_metadata` yet, so the read fails, which is not an error: the build
    /// then starts from log index 1. Reading the table directly saves probing `sqlite_master` for
    /// the table first.
    fn read_base_meta(
        conn: &rusqlite::Connection,
        path_snapshot: &str,
    ) -> Result<StateMachineData, BuildError> {
        let bytes = conn
            .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |row| {
                let bytes: Vec<u8> = row.get(0)?;
                Ok(bytes)
            })
            .ok();
        let Some(bytes) = bytes else {
            return Ok(StateMachineData::default());
        };

        deserialize_serde::<StateMachineData>(&bytes).map_err(|err| {
            BuildError::Io(format!(
                "deserializing _metadata from snapshot {path_snapshot}: {err}"
            ))
        })
    }

    /// Replays one fetched chunk of the log window on the open snapshot connection, exactly one
    /// transaction per log entry.
    ///
    /// Each entry that writes applies its statements in a transaction of its own, updates
    /// `_metadata` to that entry's log id inside the same transaction, and commits. This is the
    /// live writer's unit of atomicity: an entry is all of it or none of it, so a replay can never
    /// produce a state the live database never had, and a crash mid-window leaves the file at its
    /// last committed entry with a matching `_metadata` row that a restart resumes from.
    ///
    /// A user query error - a bad query, or a fine query meeting a DB condition it cannot satisfy -
    /// is routine day-to-day traffic and must never fail the build. The entry's transaction rolls
    /// back whole, leaves no trace, and writes no boundary row; the replay moves on, exactly like
    /// the live writer, which never exits on a DB operation and only ever stops on a filesystem
    /// issue. Only genuine FS/DB machinery failures - opening a transaction, persisting a boundary,
    /// committing - fail the build.
    ///
    /// Entries that write nothing (`RTT`, `Backup`, `Blank`, `Membership`) touch no DB, exactly
    /// like on the writer: the boundary advances with the next write entry's metadata commit, the
    /// same lazy advance the live writer does. The `membership` is carried in by the caller and
    /// advanced by every membership entry in the chunk, so the next chunk continues from it.
    ///
    /// # Panics
    /// On a `Param::StmtOutput` outside a transaction, mirroring the writer's behavior for a
    /// statement shape that can never legally reach the log.
    fn apply_chunk(
        conn: &mut rusqlite::Connection,
        entries: Vec<EntryOf<TypeConfigSqlite>>,
        membership: &mut StoredMembershipOf<TypeConfigSqlite>,
        snapshot_id: &str,
    ) -> Result<(), BuildError> {
        for entry in entries {
            let log_id = Some(entry.log_id);
            // The payload moves out of the entry; from here on every statement, parameter and
            // migration runs on owned data.
            match entry.payload {
                // No DB write: the boundary advances with the next write entry's commit.
                openraft::EntryPayload::Blank => {}
                openraft::EntryPayload::Membership(m) => {
                    *membership = StoredMembershipOf::<TypeConfigSqlite>::new(log_id, m);
                }
                openraft::EntryPayload::Normal(query) => match query {
                    QueryWrite::RTT | QueryWrite::Backup(_) => {}
                    QueryWrite::Migration(migrations) => {
                        // Mirrors the writer exactly: `migrate` panics on an inconsistent DB (a
                        // state that can never happen and needs a code change), and a DB-level
                        // error is logged and moved past. The live writer never exits on a DB
                        // operation - it only ever stops on a filesystem issue - so the replay
                        // must not either.
                        if let Err(err) = writer::migrate(conn, migrations, log_id) {
                            error!(
                                "replay: migration entry {} failed and is skipped, mirroring the \
                                 writer: {err}",
                                entry.log_id.index
                            );
                        }
                    }
                    QueryWrite::Execute(_)
                    | QueryWrite::ExecuteReturning(_)
                    | QueryWrite::Transaction(_)
                    | QueryWrite::Batch(_) => {
                        // One entry, one transaction. A user query error is routine day-to-day
                        // traffic - a bad query, or a fine query meeting a DB condition it cannot
                        // satisfy - so it must never fail the build. The live writer's rule is to
                        // never exit on a DB operation and only ever stop on a filesystem issue,
                        // and the replay mirrors it exactly: the entry transaction rolls back
                        // whole, leaves no trace, writes no boundary row, and the replay moves on.
                        let txn = conn.transaction().map_err(|err| {
                            io::Error::other(format!(
                                "opening replay transaction for entry {}: {err}",
                                entry.log_id.index
                            ))
                        })?;

                        let apply_res = match query {
                            QueryWrite::Execute(q) | QueryWrite::ExecuteReturning(q) => {
                                let state_machine::Query { sql, params } = q;
                                Self::apply_execute(&txn, &sql, params)
                            }
                            QueryWrite::Transaction(queries) => {
                                Self::apply_transaction(&txn, queries)
                            }
                            QueryWrite::Batch(sql) => Self::apply_batch(&txn, &sql),
                            QueryWrite::Migration(_) | QueryWrite::RTT | QueryWrite::Backup(_) => {
                                unreachable!("matched by the enclosing arms")
                            }
                        };

                        match apply_res {
                            Ok(()) => {
                                // The boundary advances with the entry's own commit: one entry, one
                                // transaction, one `_metadata` update. A crash mid-window leaves the
                                // file at its last committed entry with a matching `_metadata` row a
                                // restart resumes from.
                                let meta = StateMachineData {
                                    last_applied_log_id: log_id,
                                    last_membership: membership.clone(),
                                    // Every commit carries the file's own id: mid-rebuild, the
                                    // published file never claims a foreign snapshot.
                                    last_snapshot_id: Some(snapshot_id.to_string()),
                                };
                                writer::persist_metadata(&txn, &meta)
                                    .map_err(|err| BuildError::Io(err.to_string()))?;
                                txn.commit().map_err(|err| {
                                    BuildError::Io(format!(
                                        "committing replay transaction for entry {}: {err}",
                                        entry.log_id.index
                                    ))
                                })?;
                            }
                            Err(err) => {
                                // The entry transaction is dropped uncommitted: it rolls back whole
                                // and leaves no trace, and no boundary row is written. The build
                                // moves on, so a failed user query can never abort a snapshot. If
                                // the process crashes right here, the resume restarts from the last
                                // committed `_metadata` boundary - which is before this entry - so
                                // the failed query is replayed and fails the same way again;
                                // skipping its boundary write is therefore safe. Only the genuine
                                // FS/DB machinery failures above fail the build.
                                drop(txn);
                                warn!(
                                    "replay: entry {} query failed and rolled back whole (user \
                                     error, no trace, build continues): {err}",
                                    entry.log_id.index
                                );
                            }
                        }
                    }
                },
            }
        }
        Ok(())
    }

    /// Applies one `Execute` / `ExecuteReturning` statement inside the replay transaction.
    fn apply_execute(txn: &Transaction<'_>, sql: &str, params: Params) -> Result<(), BuildError> {
        let mut stmt = txn
            .prepare_cached(sql)
            .map_err(|err| BuildError::Io(format!("replay preparing {sql}: {err}")))?;

        for (idx, param) in params.into_iter().enumerate() {
            let ctx = TransactionParamContext {
                txn,
                env: &mut TransactionEnv::default(),
            };
            let value = param
                .into_sql_txn_ctx(ctx)
                .map_err(|err| BuildError::Io(format!("replay binding param on {sql}: {err}")))?;
            stmt.raw_bind_parameter(idx + 1, value)
                .map_err(|err| BuildError::Io(format!("replay binding param on {sql}: {err}")))?;
        }

        stmt.raw_execute()
            .map_err(|err| BuildError::Io(format!("replay execute {sql}: {err}")))?;
        Ok(())
    }

    /// Applies one `Transaction` entry inside the replay transaction.
    ///
    /// Statement outputs are collected exactly like the writer collects them inside a transaction,
    /// so `Param::StmtOutput` binds to the same values on a replayed cluster as on the live one.
    fn apply_transaction(
        txn: &Transaction<'_>,
        queries: Vec<state_machine::Query>,
    ) -> Result<(), BuildError> {
        let mut env = TransactionEnv::default();

        for (stmt_index, state_machine::Query { sql, params }) in queries.into_iter().enumerate() {
            let mut stmt = txn.prepare_cached(sql.as_ref()).map_err(|err| {
                BuildError::Io(format!("replay preparing transaction stmt {sql}: {err}"))
            })?;

            for (idx, param) in params.into_iter().enumerate() {
                let ctx = TransactionParamContext { txn, env: &mut env };
                let value = param.into_sql_txn_ctx(ctx).map_err(|err| {
                    BuildError::Io(format!("replay binding transaction param on {sql}: {err}"))
                })?;
                stmt.raw_bind_parameter(idx + 1, value).map_err(|err| {
                    BuildError::Io(format!("replay binding transaction param on {sql}: {err}"))
                })?;
            }

            if stmt.column_count() > 0 {
                // The statement is observable: record its first row for `Param::StmtOutput` lookups,
                // exactly like the writer's transaction path.
                let column_count = stmt.column_count();
                let mut rows = stmt.raw_query();
                if let Some(row) = rows.next().map_err(|err| {
                    BuildError::Io(format!("replay stepping observable stmt {sql}: {err}"))
                })? {
                    let mut first_row: Vec<Value> = Vec::with_capacity(column_count);
                    for col_index in 0..column_count {
                        let value = row.get(col_index).map_err(|err| {
                            BuildError::Io(format!(
                                "replay reading output column {col_index} of {sql}: {err}"
                            ))
                        })?;
                        first_row.push(value);
                    }
                    // Consume the rest of the rows so the statement runs to completion.
                    loop {
                        match rows.next() {
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(err) => {
                                return Err(BuildError::Io(format!(
                                    "replay draining observable stmt {sql}: {err}"
                                )));
                            }
                        }
                    }
                    env.push_observable_stmt(stmt_index, sql.clone(), first_row);
                }
            } else {
                stmt.raw_execute().map_err(|err| {
                    BuildError::Io(format!("replay executing transaction stmt {sql}: {err}"))
                })?;
            }
        }

        Ok(())
    }

    /// Applies one `Batch` entry inside the replay transaction.
    fn apply_batch(txn: &Transaction<'_>, sql: &str) -> Result<(), BuildError> {
        use rusqlite::fallible_iterator::FallibleIterator;

        let mut batch = rusqlite::Batch::new(txn, sql);
        while let Some(mut stmt) = batch
            .next()
            .map_err(|err| BuildError::Io(format!("replay iterating batch: {err}")))?
        {
            stmt.execute([])
                .map_err(|err| BuildError::Io(format!("replay executing batch stmt: {err}")))?;
        }
        Ok(())
    }

    // ---- file-level helpers ----

    /// Takes the exclusive per-file `flock` and holds it for as long as the returned file lives.
    /// This is the in-place build's guard: a streaming send on the same file blocks on its shared
    /// lease until the build is done.
    async fn lock_exclusive_file(path: &str) -> Result<StdFile, io::Error> {
        let path = path.to_string();
        task::spawn_blocking(move || {
            let file = std::fs::File::open(&path)?;
            file.lock()?;
            Ok(file)
        })
        .await
        .map_err(|err| io::Error::other(format!("lock task panicked: {err}")))?
    }

    /// Copies one snapshot file to another with a plain file copy. A published snapshot is closed
    /// cleanly, its WAL checkpointed and gone, so the raw bytes are already a consistent standalone
    /// database, and copying the file neither opens the source nor disturbs its concurrent readers.
    async fn copy_snapshot_file(source: &str, dest: &str) -> Result<(), io::Error> {
        let source = source.to_string();
        let dest = dest.to_string();
        task::spawn_blocking(move || -> Result<(), io::Error> {
            std::fs::copy(&source, &dest)?;
            // Make the copied bytes durable before the caller renames the file into place, so even
            // an empty replay window, which skips the rebuild fsync, publishes a complete file.
            StdFile::open(&dest)?.sync_data()?;
            Ok(())
        })
        .await
        .map_err(|err| io::Error::other(format!("copy task panicked: {err}")))?
    }

    /// fsyncs a directory, so a rename or a removal inside it survives a crash.
    async fn fsync_dir(dir: &str) -> Result<(), io::Error> {
        fs::File::open(dir).await?.sync_data().await?;
        Ok(())
    }

    /// Packs a streamed file handle and the boundary it carries into the snapshot openraft sends.
    pub(crate) fn snapshot_of(
        snapshot: tokio::fs::File,
        meta: StateMachineData,
    ) -> SnapshotOf<TypeConfigSqlite, tokio::fs::File> {
        Snapshot {
            meta: SnapshotMetaOf::<TypeConfigSqlite> {
                last_log_id: meta.last_applied_log_id,
                last_membership: meta.last_membership,
            },
            snapshot,
        }
    }
}
