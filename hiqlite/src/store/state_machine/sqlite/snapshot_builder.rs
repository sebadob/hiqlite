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
//! folder, so no two folder mutations interleave. A per-file `flock` on a `{name}.lock` sidecar is
//! the streaming lease: it keeps a file a peer is reading from being mutated underneath it, and an
//! in-place build takes it exclusively for the duration of its mutation. The lock lives on the
//! sidecar, never on the database file itself, because SQLite's own locking and `flock` contend on
//! one file while builds write through SQLite under their exclusive lease.
//!
//! The guarantee a rebuild carries is identity of user data: the rows of the rebuilt file equal the
//! rows of the live database at the same log boundary, compared row for row in tests against a
//! classic `VACUUM INTO` twin. File bytes are not part of the guarantee - SQLite header fields,
//! `sqlite_master` details, ANALYZE statistics and the boundary row itself are pipeline details.

use crate::dto::DtoEntryCodec;
use crate::helpers::deserialize_serde;
use crate::store::state_machine::sqlite::TypeConfigSqlite;
use crate::store::state_machine::sqlite::param::param_bind_positions;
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
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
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

/// The suffix of the classic `VACUUM` twin files the `__test-double-snapshots` feature publishes
/// next to each incremental snapshot (`{name}-classic`), so the integration test can compare the
/// user data of both content for content. Not a UUID, so no snapshot lookup ever picks them up.
const TWIN_SUFFIX: &str = "-classic";

/// The fixed file name a peer's snapshot streams into while it arrives, before the install renames
/// it into place. Not a UUID, so no snapshot lookup ever picks it up, and a sweep keeps it because
/// an install can be mid-stream while a build sweeps the folder - see `sweep` for why.
pub(crate) const SNAPSHOT_RECEIVE_FILE: &str = "temp";

/// Errors of an incremental build, told apart by what they mean.
#[derive(Debug)]
enum BuildError {
    /// The log window behind the snapshot is not fully in the log store - a purge ran past it, as
    /// after a corrupted WAL was healed and its hole cleared.  Replay can never carry state the log
    /// no longer holds, so a build meeting this falls back to the classic vacuum of the live
    /// database (`classic_fallback`) instead of failing or publishing a partial snapshot.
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

/// An `flock` lease on a snapshot file's `{name}.lock` sidecar.
///
/// Wraps the `std::fs::File` that `flock` requires. The inner file is never read from or
/// written to - it exists only as a lock guard: holding it holds the lease, dropping it
/// releases the lease. `flock` has no tokio equivalent, so the `StdFile` only ever appears
/// inside `spawn_blocking` closures and sync functions; async code passes this guard around
/// without ever touching the inner handle.
#[derive(Debug)]
pub struct SnapshotLock(StdFile);

/// A snapshot file handed to openraft for streaming, together with the shared sidecar `flock` that
/// keeps an in-place rebuild away until the handle is dropped. The lock lives on the `{name}.lock`
/// sidecar and never on the database file itself: SQLite's own locking and `flock` contend on one
/// file, and every lease holder reads and writes through SQLite.  This is the `SnapshotData` of
/// the SQLite state machine, the network layer and the snapshot builder.
pub struct LeasedSnapshot {
    /// Box-pinned: `tokio::fs::File` is not `Unpin`, and streaming reads it through its
    /// `AsyncRead` impl, which only works on a `Pin<&mut File>`.
    file: Pin<Box<tokio::fs::File>>,
    /// The streaming lease.  Only `publish_lease` hands a snapshot to a peer, and it always takes
    /// one; install receivers never stream back out and carry none.
    _lock: Option<SnapshotLock>,
    /// Where these bytes live on disk, and what installing one means - see `SnapshotSource`.
    source: SnapshotSource,
}

/// The origin of a [`LeasedSnapshot`]'s bytes on disk, which decides what installing one does.
pub(crate) enum SnapshotSource {
    /// A peer streamed the file into the agreed receive path.  Installing publishes that copy by
    /// renaming it under the snapshot's own id, superseding whatever the folder held before.
    Received(String),
    /// This node's own published snapshot file.  openraft's startup restore hands one back through
    /// `install_snapshot` when the live database sits behind it; restoring from it leaves the file
    /// published where it is, because renaming or reaping it would churn the folder for nothing.
    Published(String),
}

impl LeasedSnapshot {
    /// Wraps a received install file for openraft's install path.  The receiving side writes the
    /// file through its own handle at `received_path`, and openraft never streams it back to a
    /// peer, so no lease is taken.
    pub(crate) fn from_received_file(file: tokio::fs::File, received_path: String) -> Self {
        Self {
            file: Box::pin(file),
            _lock: None,
            source: SnapshotSource::Received(received_path),
        }
    }

    /// Where these bytes live on disk, and which install behavior that implies.
    pub(crate) fn source(&self) -> &SnapshotSource {
        &self.source
    }
}

impl AsyncRead for LeasedSnapshot {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().file.as_mut().poll_read(cx, buf)
    }
}

/// How a snapshot rebuild replays the Raft log window that is missing behind the snapshot.
///
/// `InPlace` (the default) mutates the existing snapshot file directly, so the node never holds
/// more than one snapshot file.  While the rebuild mutates the file it holds an exclusive lock on
/// it, so a snapshot that a peer is about to receive waits the seconds the rebuild takes, and then
/// streams the fresh file.  When a shared lease already holds the file - an active send, or
/// openraft's startup recovery holding its current snapshot while it asks for a rebuild - the
/// exclusive lock cannot be taken without waiting behind a holder that releases only after this
/// build ends, so that one build degrades to a fresh copy of the same base instead.
///
/// `FreshCopy` rebuilds on a copy: the current snapshot file is copied to a new file first and the
/// replay runs on that copy.  A file that may be streamed to a peer is never touched, so no send
/// ever waits, but the node holds two snapshot files for the duration of the rebuild - double the
/// snapshot storage, plus the cost of copying the file.
///
/// In place is the default because the rebuild is crash-safe by construction and the wait a send
/// takes is short.  Pick `FreshCopy` when snapshots must keep streaming while rebuilds run and the
/// extra storage is affordable.  A build that finds no base snapshot at all - as after a backup
/// restore - goes through the writer's classic vacuum instead, in either mode; see `build_classic`.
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
    type SnapshotData = LeasedSnapshot;

    #[tracing::instrument(level = "trace", skip(self))]
    async fn build_snapshot(
        &mut self,
    ) -> Result<SnapshotOf<TypeConfigSqlite, Self::SnapshotData>, io::Error> {
        // One folder mutation at a time: this lock serializes builds against snapshot installs and
        // every other folder mutation, and it is held for the whole build because an in-place rebuild
        // mutates the published file step by step. The guard is taken on a clone of the lock so it
        // borrows a local, not `self`, and the build below can still take `&mut self`. Read paths stay
        // outside this lock by design - see `get_current_snapshot` in the state machine for why.
        let folder_lock = self.snapshot_lock.clone();
        let _folder = folder_lock.write().await;
        self.build_snapshot_locked().await
    }
}

impl SQLiteSnapshotBuilder {
    /// Builds the current snapshot while the caller holds the snapshot folder write lock.
    async fn build_snapshot_locked(
        &mut self,
    ) -> Result<SnapshotOf<TypeConfigSqlite, LeasedSnapshot>, io::Error> {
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

        Self::sweep(&self.path_snapshots).await;
        let latest = Self::latest_snapshot(&self.path_snapshots).await;

        let built = match latest {
            // A build without a base file would replay the log onto an empty one - but after a
            // backup restore the log starts over after the restored state, so replay alone can
            // never carry that state.  The writer's classic `VACUUM main INTO` of the live
            // database captures everything in one shot, and the database is tiny at that point.
            // Later builds replay onto the file this produces.
            None => self.build_classic().await,
            Some(name) if self.snapshot_in_place == SnapshotBuildMode::InPlace => {
                match self.build_in_place(&name, &ack_meta).await {
                    Err(BuildError::LogWindow(reason)) => {
                        self.classic_fallback(&name, reason).await
                    }
                    built => built,
                }
            }
            Some(name) => match self.build_fresh(&name, &ack_meta).await {
                Err(BuildError::LogWindow(reason)) => self.classic_fallback(&name, reason).await,
                built => built,
            },
        };
        let (built, built_name) = built.map_err(|err| io::Error::other(err.to_string()))?;

        // Test-only twin: a classic `VACUUM INTO` snapshot of the live database next to the file
        // this build published, under `{name}-classic`, so the integration test can compare the
        // user data of both files content for content.
        #[cfg(feature = "__test-double-snapshots")]
        {
            self.publish_twin(&built_name).await?;
        }

        Ok(built)
    }

    /// Builds the current snapshot and copies its database file to `dest` while holding the
    /// snapshot folder write lock. Holding the lock until the copy is done keeps a concurrent
    /// snapshot install from superseding the file while the backup lease still keeps it alive.
    pub(crate) async fn copy_snapshot_for_backup(
        &mut self,
        dest: &str,
    ) -> Result<String, io::Error> {
        let folder_lock = self.snapshot_lock.clone();
        let _folder = folder_lock.write().await;
        let snapshot = self.build_snapshot_locked().await?;
        let source_path = match snapshot.snapshot.source() {
            SnapshotSource::Published(path) => path.clone(),
            SnapshotSource::Received(_) => {
                unreachable!("build_snapshot() never returns a received file")
            }
        };
        Self::copy_snapshot_file(&source_path, dest).await?;
        // Release the lease before the folder lock, so an install waiting on the lock can reap the
        // superseded snapshot immediately.
        drop(snapshot);
        Ok(source_path)
    }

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

    /// Removes debris a crashed operation left in the snapshot folder: the staged `.tmp` of an
    /// aborted build or publish, and the WAL sidecars of a staged `{uuid}~` copy that never
    /// published. The receive file of a peer stream is kept: builds serialize folder mutations
    /// through the folder lock, but an install validates and restores its received file before it
    /// takes that lock, so a build sweeping here can meet a live stream writing into `temp`. An
    /// aborted install leaves that file behind until the next stream truncates it on its first
    /// chunk, which keeps the debris bounded.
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
            // A WAL sidecar of a published snapshot is not debris: opening that snapshot in
            // read-write mode recovers and deletes it, which is exactly what a crashed build
            // needs. The sidecar of anything else - the staged `{uuid}~` copy of a crashed
            // fresh-copy build, whose base is never published - is debris together with its base,
            // so only a UUID base keeps a `-wal` file.
            let is_wal_sidecar = name
                .strip_suffix("-wal")
                .is_some_and(|base| Uuid::parse_str(base).is_ok());
            // A lease sidecar belongs to its snapshot and goes with it; deleting one under a live
            // lease would split the lock from its holder.
            let is_lock_sidecar = name.ends_with(".lock");
            let is_twin = name.ends_with(TWIN_SUFFIX);
            // The receive file of a peer stream. Kept even when no stream is visibly running: the
            // chunks open the file one at a time, so a sweep cannot tell an idle file from a
            // mid-stream one, and deleting it would make the next chunk re-create it and lose the
            // head of the received snapshot.
            let is_receive_file = name == SNAPSHOT_RECEIVE_FILE;
            if is_uuid || is_wal_sidecar || is_lock_sidecar || is_twin || is_receive_file {
                continue;
            }
            info!("Sweeping '{name}' from the snapshots folder");
            if let Err(err) = tokio::fs::remove_file(entry.path()).await {
                error!("Error sweeping '{name}' from snapshots dir: {err}");
            }
        }
    }

    /// Full folder scan run once a new snapshot is published: every UUID snapshot except the one to
    /// keep goes, together with its WAL sidecars, and so does every twin whose parent is not the kept
    /// file - superseded or gone - plus any lease file or sidecar whose snapshot file is absent. A
    /// file under an active streaming lease survives the removal and a later scan reaps it. A snapshot
    /// install and a fresh-copy build both supersede the previous latest and leave it on disk, so
    /// this runs once the new file is published and leased.
    pub(crate) async fn delete_old_snapshots(path_snapshots: &str, keep_name: &str) {
        let mut list = match tokio::fs::read_dir(path_snapshots).await {
            Ok(list) => list,
            Err(err) => {
                warn!("Error reading snapshots dir while cleaning up: {err:?}");
                return;
            }
        };

        // The folder holds a handful of files, so one listing feeds every decision below: which
        // snapshot files exist tells us whether a sidecar or twin belongs to a survivor.
        let mut names = Vec::new();
        loop {
            let entry = match list.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    warn!("Error reading directory entries while cleaning up: {err:?}");
                    break;
                }
            };
            names.push(entry.file_name().to_string_lossy().into_owned());
        }

        for name in &names {
            if name == keep_name {
                continue;
            }

            if Uuid::parse_str(name).is_ok() {
                // A superseded snapshot: the lease-guarded removal takes its lock sidecar and any WAL
                // sidecar with it.
                let path = Path::new(path_snapshots).join(name);
                match Self::remove_unleased_snapshot(&path).await {
                    Ok(true) => info!("Removing superseded snapshot {name}"),
                    Ok(false) => {
                        info!(
                            "Keeping superseded snapshot {name}, a streaming lease still holds it"
                        );
                    }
                    Err(err) => error!("Error removing superseded snapshot {name}: {err}"),
                }
                continue;
            }

            if let Some(parent) = name.strip_suffix(TWIN_SUFFIX) {
                // The kept file's own twin stays for the test comparison, every other twin is debris
                // of a superseded or gone parent and never leased, so it goes plainly.
                if parent != keep_name && Uuid::parse_str(parent).is_ok() {
                    info!("Removing superseded twin {name}");
                    if let Err(err) =
                        tokio::fs::remove_file(Path::new(path_snapshots).join(name)).await
                    {
                        error!("Error removing superseded twin {name}: {err}");
                    }
                }
                continue;
            }

            // A lease file whose snapshot is gone has no holder left to split the lock from: it is
            // debris of a removal whose own lease-file delete raced a reopening, and goes plainly.
            // One whose snapshot still exists belongs to a survivor or to a live send and stays.
            if let Some(base) = name.strip_suffix(".lock") {
                if Uuid::parse_str(base).is_ok() && !names.iter().any(|existing| existing == base) {
                    info!("Removing orphaned lease file {name}");
                    if let Err(err) =
                        tokio::fs::remove_file(Path::new(path_snapshots).join(name)).await
                    {
                        error!("Error removing orphaned lease file {name}: {err}");
                    }
                }
                continue;
            }

            // A WAL sidecar whose snapshot file is gone can never recover anything, so it is debris;
            // one whose snapshot still exists belongs to a survivor or to crash recovery and stays.
            let base = name
                .strip_suffix("-wal")
                .or_else(|| name.strip_suffix("-shm"))
                .unwrap_or("");
            if !base.is_empty()
                && Uuid::parse_str(base).is_ok()
                && !names.iter().any(|existing| existing == base)
            {
                info!("Removing orphaned sidecar {name}");
                if let Err(err) = tokio::fs::remove_file(Path::new(path_snapshots).join(name)).await
                {
                    error!("Error removing orphaned sidecar {name}: {err}");
                }
            }
        }
    }

    /// Removes a superseded snapshot file unless a streaming lease still holds it. The lease check is
    /// the exclusive `flock` on the `{name}.lock` sidecar: taking it proves no send reads the file, so
    /// the snapshot goes together with its WAL sidecars, and a held lease leaves them all alone. The
    /// lease file itself is removed only after this handle to it is closed, so the deletion never races
    /// the lock guarding it, and a removal that still fails is left to the next scan, which reaps
    /// orphaned lease files. Returns whether the file was removed, or `false` when a lease kept it in
    /// place.
    async fn remove_unleased_snapshot(path: &Path) -> Result<bool, io::Error> {
        let path = path.to_path_buf();
        task::spawn_blocking(move || -> Result<bool, io::Error> {
            let Some(lock) = Self::try_lock_exclusive_file_blocking(&path.to_string_lossy())?
            else {
                // The lock would block, so a shared streaming lease holds this snapshot. Leave it.
                return Ok(false);
            };

            std::fs::remove_file(&path)?;
            // Sidecars of a removed snapshot can never recover anything. They only exist after
            // a crash mid-build or an open in flight, so a missing one is the normal case and
            // one still held is raced by a later scan, not fatal here.
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = path.as_os_str().to_owned();
                sidecar.push(suffix);
                match std::fs::remove_file(&sidecar) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => warn!(
                        "Sidecar {} of a removed snapshot stays until a later scan: {err}",
                        sidecar.to_string_lossy()
                    ),
                }
            }
            // Close our handle and release the exclusive lease before the lease file goes,
            // so the deletion never races the lock that guards it.
            drop(lock);
            match std::fs::remove_file(Self::lease_path(&path.to_string_lossy())) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => warn!(
                    "Lease file of removed snapshot {} stays until a later scan: {err}",
                    path.to_string_lossy()
                ),
            }
            Ok(true)
        })
        .await
        .map_err(|err| io::Error::other(format!("lock task panicked: {err}")))?
    }

    /// The path of the sidecar lock file a snapshot leases on. The lock never lives on the
    /// database file itself: SQLite's own locking and `flock` contend on one file, and builds hold
    /// the exclusive lease while writing through SQLite.
    fn lease_path(path_snapshot: &str) -> String {
        format!("{path_snapshot}.lock")
    }

    /// Opens the sidecar lock file of a snapshot, creating it when the snapshot was published
    /// before any lease existed.
    fn lease_file_blocking(path_snapshot: &str) -> Result<StdFile, io::Error> {
        StdFile::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(Self::lease_path(path_snapshot))
            .map_err(|err| io::Error::other(format!("open snapshot lock file: {err}")))
    }

    /// Opens a snapshot file for reading under a shared sidecar `flock`, as the streaming lease
    /// openraft receives from `build_snapshot()` and `get_current_snapshot()`.
    ///
    /// While the lease is alive an in-place rebuild does not wait on it - it builds a fresh copy
    /// instead - so a file that is being streamed to a peer is never mutated underneath it.  The
    /// handle carries the lease until openraft drops it, and a superseded file under an active
    /// lease is kept in place instead of being removed.
    pub(crate) async fn publish_lease(path_snapshot: &str) -> Result<LeasedSnapshot, io::Error> {
        let path = path_snapshot.to_string();
        task::spawn_blocking(move || {
            let lock = Self::lease_file_blocking(&path)?;
            lock.lock_shared()
                .map_err(|err| io::Error::other(format!("lock snapshot lease {path}: {err}")))?;
            let file = StdFile::open(&path).map_err(|err| {
                io::Error::other(format!("open snapshot for streaming {path}: {err}"))
            })?;
            Ok::<LeasedSnapshot, io::Error>(LeasedSnapshot {
                file: Box::pin(tokio::fs::File::from_std(file)),
                _lock: Some(SnapshotLock(lock)),
                source: SnapshotSource::Published(path.clone()),
            })
        })
        .await?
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
            .map_err(|err| io::Error::other(format!("sql writer gone: {err}")))?;
        let meta = rx
            .await
            .map_err(|err| io::Error::other(format!("boundary ack dropped: {err}")))?;
        Ok(meta)
    }

    /// Rebuilds the latest snapshot file in place up to `ack`. The exclusive per-file lease is held
    /// for the whole mutation, so a streaming send that starts while the rebuild runs waits for it
    /// instead of reading a half-built one.  A build that finds the lease already taken - an active
    /// send, or openraft holding its current snapshot across a rebuild request - rebuilds on a fresh
    /// copy instead, because waiting there could never end: the holder releases only once this
    /// build returns.
    async fn build_in_place(
        &mut self,
        name: &str,
        ack: &StateMachineData,
    ) -> Result<(SnapshotOf<TypeConfigSqlite, LeasedSnapshot>, String), BuildError> {
        let path = format!("{}/{}", self.path_snapshots, name);

        // The exclusive lease, held across the whole rebuild. It blocks any streaming send that
        // starts now.  When a shared lease holds the file the wait could never end - the holder
        // releases only after this build returns - so the build degrades to a fresh copy.
        let Some(lock) = Self::try_lock_exclusive_file(&path).await? else {
            warn!(snapshot = %name, "Snapshot lease held by an active send - rebuilding on a fresh copy");
            return self.build_fresh(name, ack).await;
        };

        let meta = self
            .replay_window(path.clone(), ack, name.to_string())
            .await?;

        // The file is fully rebuilt and consistent; release the exclusive lease before handing the
        // file back under a shared one.
        drop(lock);

        let lease = Self::publish_lease(&path).await?;
        // The rebuild superseded nothing itself, but UUID files from earlier builds or from the
        // writer era can linger in the folder: reap them now that the rebuilt file is published
        // and leased, so only the latest one survives.
        Self::delete_old_snapshots(&self.path_snapshots, name).await;
        Ok((Self::snapshot_of(lease, meta), name.to_string()))
    }

    /// Builds a fresh snapshot: the source snapshot is copied to a new file first and the rebuild
    /// runs on that copy, so the source keeps serving sends unblocked.  A build without a source
    /// never reaches here - `build_snapshot` sends it to `build_classic` - so the copy always has
    /// content to replay onto.  The copy is published by an atomic rename. The build does not
    /// delete the superseded source, because that would remove the only good snapshot before the
    /// new one is published to openraft. Removing superseded files is a cleanup concern.
    async fn build_fresh(
        &mut self,
        source: &str,
        ack: &StateMachineData,
    ) -> Result<(SnapshotOf<TypeConfigSqlite, LeasedSnapshot>, String), BuildError> {
        // The new snapshot gets a UUID name, but the rebuild runs on a temp name that is not a
        // UUID, so no snapshot lookup ever sees the half-built file before its rename publishes it.
        let new_name = Uuid::now_v7().to_string();
        let new_path = format!("{}/{}", self.path_snapshots, new_name);
        let temp_path = format!("{new_path}~");

        let source_path = format!("{}/{}", self.path_snapshots, source);
        Self::copy_snapshot_file(&source_path, &temp_path).await?;

        let meta = self
            .replay_window(temp_path.clone(), ack, new_name.clone())
            .await?;

        // The rename publishes the copy as the node's latest snapshot in one atomic step, and
        // syncing the folder entry runs in the same blocking task.
        let rename_from = temp_path.clone();
        let rename_to = new_path.clone();
        let snapshots_dir = self.path_snapshots.clone();
        let publish_name = new_name.clone();
        task::spawn_blocking(move || -> Result<(), io::Error> {
            std::fs::rename(&rename_from, &rename_to).map_err(|err| {
                io::Error::other(format!("publishing fresh snapshot {publish_name}: {err}"))
            })?;
            Self::fsync_dir_blocking(&snapshots_dir)
        })
        .await
        .map_err(|err| io::Error::other(format!("publish task panicked: {err}")))??;

        let lease = Self::publish_lease(&new_path).await?;
        // The new file is published, so the superseded sources can be reaped now, each one skipped
        // if a streaming lease still holds it.
        Self::delete_old_snapshots(&self.path_snapshots, &new_name).await;
        Ok((Self::snapshot_of(lease, meta), new_name))
    }

    /// The writer's classic `VACUUM main INTO` snapshot of the live database, used wherever
    /// incremental replay alone can never carry state: the first snapshot of a node, after its
    /// snapshots folder lost every file - a backup restore replaces the database but the log starts
    /// over after the restored state - and after a purge ran past the replay window behind an
    /// existing base (`classic_fallback`).  The live database always holds everything the node has
    /// applied up to the ack boundary, and that boundary travels with the vacuum's answer, so no
    /// read-back is needed.  Later builds have this file as their base and replay incrementally
    /// onto it.
    async fn build_classic(
        &self,
    ) -> Result<(SnapshotOf<TypeConfigSqlite, LeasedSnapshot>, String), BuildError> {
        // One id serves the file name and its `_metadata` row, so this seed names itself instead of
        // claiming another file as its own.
        let id = Uuid::now_v7();
        let new_name = id.to_string();
        let new_path = format!("{}/{}", self.path_snapshots, new_name);

        let (ack, rx) = oneshot::channel();
        let req = WriterRequest::Snapshot(SnapshotRequest {
            snapshot_id: new_name.clone(),
            path: new_path.clone(),
            ack,
        });
        self.write_tx
            .send_async(req)
            .await
            .map_err(|err| BuildError::Io(format!("sql writer gone: {err}")))?;
        // The writer persists its metadata, vacuums the live database into the file and answers
        // with the boundary that file describes.
        let resp = rx
            .await
            .map_err(|err| BuildError::Io(format!("classic snapshot ack dropped: {err}")))??;

        // The file is complete the moment the writer answered; take the streaming lease over it
        // exactly like any other published snapshot, so an in-place rebuild waits for a send on it.
        let lease = Self::publish_lease(&new_path)
            .await
            .map_err(|err| BuildError::Io(format!("lease classic snapshot {new_path}: {err}")))?;
        // Every publish path reaps the folder once its new file is leased, so debris of earlier
        // builds or of the writer era cannot linger beside this seed.
        Self::delete_old_snapshots(&self.path_snapshots, &new_name).await;
        Ok((Self::snapshot_of(lease, resp.meta), new_name))
    }

    /// Builds a classic snapshot because a purge ran past the replay window behind an incremental
    /// base.  The live database has applied everything up to the ack boundary, so the writer's
    /// vacuum captures the state replay could no longer reach.  `build_classic` reaps the superseded
    /// base once the new file is published; a file under an active lease survives and a later build or
    /// install cleans it up.
    async fn classic_fallback(
        &self,
        base: &str,
        reason: String,
    ) -> Result<(SnapshotOf<TypeConfigSqlite, LeasedSnapshot>, String), BuildError> {
        warn!(
            snapshot = %base,
            reason = %reason,
            "Purge ran past the snapshot window - classic vacuum of the live database"
        );
        self.build_classic().await
    }

    /// The test-only twin: asks the writer for a classic `VACUUM INTO` snapshot of the live
    /// database under `{built_name}-classic`, next to the file the build published. The writer
    /// publishes it into its own fresh file, so no lock is involved, and the integration test
    /// compares the user data of both files against each other.
    #[cfg(feature = "__test-double-snapshots")]
    async fn publish_twin(&self, built_name: &str) -> Result<(), io::Error> {
        let twin_path = format!("{}/{}{TWIN_SUFFIX}", self.path_snapshots, built_name);
        let (ack, rx) = oneshot::channel();
        let req = WriterRequest::Snapshot(SnapshotRequest {
            // The twin carries its own name as its id, the same way every published file does.
            snapshot_id: format!("{built_name}{TWIN_SUFFIX}"),
            path: twin_path.clone(),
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
        let base_meta = if let Some(meta) = base_meta {
            meta
        } else {
            // An empty file rebuilds from log index 1, which is only possible while entry 1
            // is still on disk. With nothing committed there is no window to replay at all.
            if boundary > 0 && !Self::log_holds_index_1(&mut self.log_reader).await? {
                panic!(
                    "snapshot {path} is empty and the Raft log no longer holds entry 1: a clean \
                     rebuild is impossible and the data is inconsistent - the node must leave \
                     the cluster and rejoin, resyncing from its peers"
                );
            }
            StateMachineData::default()
        };
        let from = base_meta
            .last_applied_log_id
            .map_or(1, |log_id| log_id.index + 1);
        if from > boundary {
            // The file is already at or ahead of the acknowledged position: nothing to replay and
            // no vacuum to pay for. Its identity still gets stamped - every published file names
            // itself, and a fresh-copy build would otherwise carry the source file's id into a file
            // whose source is about to be reaped. The boundary stays the file's own one: it may sit
            // ahead of the ack, and regressing it would move the snapshot backwards.
            let mut stamped = base_meta;
            stamped.last_snapshot_id = Some(file_name.clone());
            let stamp_path = path;
            let stamped = task::spawn_blocking(move || -> Result<StateMachineData, BuildError> {
                let txn = conn.transaction().map_err(|err| {
                    io::Error::other(format!("opening stamp transaction on {stamp_path}: {err}"))
                })?;
                writer::persist_metadata(&txn, &stamped).map_err(|err| {
                    io::Error::other(format!("stamping identity on {stamp_path}: {err}"))
                })?;
                txn.commit().map_err(|err| {
                    io::Error::other(format!(
                        "committing stamp transaction on {stamp_path}: {err}"
                    ))
                })?;
                // Closing the connection checkpoints the stamp into the file and removes the WAL
                // sidecars, and the sync puts those bytes on disk before the build is done. The
                // folder entry itself does not change - the file already existed - so there is no
                // directory to sync here.
                drop(conn);
                Self::sync_file_bytes_blocking(&stamp_path).map_err(|err| {
                    io::Error::other(format!("sync snapshot {stamp_path}: {err}"))
                })?;
                Ok(stamped)
            })
            .await
            .map_err(|err| BuildError::Io(format!("build task panicked: {err}")))??;
            return Ok(stamped);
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

            // The file itself must be on disk before the build is done. Its directory entry only
            // gets a sync where a directory can be opened and flushed at all - Windows refuses to
            // open one through std, so there the entry durability rides on the file sync above,
            // exactly like `atomic_file_switch` and the writer's own publish path.
            Self::sync_file_bytes_blocking(&path_for_sync)
                .map_err(|err| io::Error::other(format!("sync snapshot {path_for_sync}: {err}")))?;
            #[cfg(unix)]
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
    ///
    /// No `CREATE`: every build target exists by the time this opens - an in-place rebuild mutates
    /// the published file, a fresh copy is copied into place before the replay starts, and a node
    /// without a base file never reaches here at all but seeds through the writer's classic
    /// `VACUUM INTO` instead.  A missing file has to fail the open honestly: creating it empty
    /// would bury that fact under a misleading "no such table" error from the first replay write.
    fn open_build_conn(path_snapshot: &str) -> Result<rusqlite::Connection, io::Error> {
        let conn = rusqlite::Connection::open_with_flags(
            path_snapshot,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .map_err(|err| io::Error::other(format!("open snapshot for build: {err}")))?;
        // A build connection runs a single window and never needs the writer's statement cache
        // tuning, so rusqlite's default cache capacity is fine here.
        StateMachineSqlite::apply_pragmas(&conn, false, 0).map_err(|err| {
            io::Error::other(format!("apply pragmas on snapshot build conn: {err}"))
        })?;
        // The boundary table every replay commit writes into. The writer creates it at its own
        // startup, and a build connection must too, or the first entry fails a build that starts
        // from zero with "no such table: _metadata".
        conn.execute(
            r"CREATE TABLE IF NOT EXISTS _metadata
            (
                key  TEXT    NOT NULL
                    CONSTRAINT _metadata_pk
                        PRIMARY KEY,
                data BLOB    NOT NULL
            )",
            (),
        )
        .map_err(|err| {
            io::Error::other(format!("create _metadata on snapshot build conn: {err}"))
        })?;
        StateMachineSqlite::overwrite_non_det_fns(&conn);
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|err| io::Error::other(format!("set synchronous on build conn: {err}")))?;
        Ok(conn)
    }

    /// Reads the boundary a snapshot file currently carries out of its `_metadata` table. `None`
    /// means the file holds no user data and no usable boundary: the caller then decides whether a
    /// clean rebuild from log index 1 is still possible. A transient read failure is not absence:
    /// it propagates so the build fails and can retry, the way `log_holds_index_1` does for the
    /// log store. A file with user data but no usable boundary is inconsistent beyond any local
    /// recovery.
    ///
    /// # Panics
    /// When the file carries user tables but no usable `_metadata` boundary, or when the boundary
    /// row cannot be decoded: both mean a corrupted snapshot whose only healing is rejoining the
    /// cluster and resyncing from its peers.
    fn read_base_meta(
        conn: &rusqlite::Connection,
        path_snapshot: &str,
    ) -> Result<Option<StateMachineData>, BuildError> {
        let result = conn.query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |row| {
            let bytes: Vec<u8> = row.get(0)?;
            Ok(bytes)
        });

        let bytes = match result {
            Ok(bytes) => bytes,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Self::no_usable_boundary(
                    conn,
                    path_snapshot,
                    "the boundary row is missing",
                );
            }
            Err(err) if Self::is_transient_read_error(&err) => {
                return Err(BuildError::Io(format!(
                    "reading the boundary row of {path_snapshot} failed: {err}"
                )));
            }
            Err(err) => {
                return Self::no_usable_boundary(
                    conn,
                    path_snapshot,
                    &format!("reading the boundary row failed: {err}"),
                );
            }
        };

        match deserialize_serde::<StateMachineData>(&bytes) {
            Ok(meta) => Ok(Some(meta)),
            Err(err) => Self::no_usable_boundary(
                conn,
                path_snapshot,
                &format!("the boundary row does not decode: {err}"),
            ),
        }
    }

    /// The `_metadata` boundary is unusable. A file that still carries user data is corrupted and
    /// can only be healed by rejoining; an empty file is a clean slate whose rebuild needs the log
    /// to still reach back to index 1, which the caller verifies before replaying from 1.
    ///
    /// # Panics
    /// When the file carries user tables: such a snapshot is inconsistent and unrecoverable
    /// locally, and the node must rejoin and resync from its peers.
    fn no_usable_boundary(
        conn: &rusqlite::Connection,
        path_snapshot: &str,
        cause: &str,
    ) -> Result<Option<StateMachineData>, BuildError> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' AND name != '_metadata'",
            )
            .map_err(|err| BuildError::Io(format!("listing tables of {path_snapshot}: {err}")))?;
        let mut tables = Vec::new();
        for name in stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|err| BuildError::Io(format!("listing tables of {path_snapshot}: {err}")))?
        {
            tables.push(name.map_err(|err| {
                BuildError::Io(format!("listing tables of {path_snapshot}: {err}"))
            })?);
        }

        if !tables.is_empty() {
            panic!(
                "snapshot {path_snapshot} carries user data ({}) but no usable _metadata boundary \
                 ({cause}): the snapshot is inconsistent and cannot be recovered locally - the \
                 node must leave the cluster and rejoin, resyncing from its peers",
                tables.join(", ")
            );
        }

        Ok(None)
    }

    /// Whether the log store still holds entry 1: a clean rebuild onto an empty snapshot can only
    /// replay the whole history while it does. A failing read is not absence - it propagates so
    /// the build fails and can retry, instead of panicking about a log that may be perfectly fine.
    async fn log_holds_index_1(
        log_reader: &mut LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>,
    ) -> Result<bool, BuildError> {
        match log_reader.try_get_log_entries(1..=1).await {
            Ok(entries) => Ok(!entries.is_empty()),
            Err(err) => Err(BuildError::Io(format!(
                "checking whether the log store holds entry 1: {err}"
            ))),
        }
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
    /// back whole, leaves no trace, and writes no boundary row, and the replay moves on. The live
    /// writer answers the same query with an Err and no data, so both sides end up without the
    /// entry. Only genuine FS/DB machinery failures - opening a transaction, persisting a boundary,
    /// committing - fail the build.
    ///
    /// The equivalence covers every deterministic outcome: the same entry against the same state
    /// fails the same way on both sides. A transient condition that hits only one side can still
    /// diverge - an outside locker of the snapshot file during a build, or a disk-pressure window
    /// over one file and not the other - and nothing in the log records which side an entry failed
    /// on. The replay's skipped-entry logs, each naming its entry index, are the audit trail for
    /// exactly that case.
    ///
    /// Entries that write nothing (`RTT`, `Backup`, `Blank`, `Membership`) touch no DB, exactly
    /// like on the writer: the boundary advances with the next write entry's metadata commit, the
    /// same lazy advance the live writer does. The `membership` is carried in by the caller and
    /// advanced by every membership entry in the chunk, so the next chunk continues from it.
    ///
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
                        // satisfy - so it must never fail the build. The live writer returns every
                        // DB error and keeps running, and the replay follows it: the entry
                        // transaction rolls back whole, leaves no trace, writes no boundary row,
                        // and the replay moves on. That holds for every deterministic outcome -
                        // see `apply_chunk` for the transient-failure residual and its audit trail.
                        //
                        // The bundling is deliberate and must not be split away from the entry: on
                        // this side the entry's data and its `_metadata` boundary commit in the same
                        // transaction. The live writer may persist `_metadata` lazily because a
                        // crashed database without a clean shutdown is wiped and rebuilt on the next
                        // restart, but a snapshot file mid-build has no such fallback - it resumes
                        // only from its last committed boundary, so data and boundary must never
                        // disagree.
                        let txn = conn.transaction().map_err(|err| {
                            io::Error::other(format!(
                                "opening replay transaction for entry {}: {err}",
                                entry.log_id.index
                            ))
                        })?;

                        let apply_res = match query {
                            QueryWrite::Execute(q) => {
                                let state_machine::Query { sql, params } = q;
                                Self::apply_execute(&txn, &sql, params)
                            }
                            QueryWrite::ExecuteReturning(q) => {
                                let state_machine::Query { sql, params } = q;
                                Self::apply_execute_returning(&txn, &sql, params)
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
                                if let Err(err) = txn.commit() {
                                    // A COMMIT reports the conditions SQLite checks only at commit
                                    // time - above all a deferred foreign key violation - and those
                                    // are daily user errors exactly like the ones the live writer
                                    // answers with an Err. SQLite has already rolled the entry back
                                    // whole, so its boundary is skipped and the replay moves on.
                                    // Only genuine machinery failures fail the build.
                                    if Self::is_user_condition(&err) {
                                        warn!(
                                            "replay: entry {} rejected by a DB condition at commit \
                                             and rolled back whole (user error, no trace, build \
                                             continues): {err}",
                                            entry.log_id.index
                                        );
                                    } else {
                                        return Err(BuildError::Io(format!(
                                            "committing replay transaction for entry {}: {err}",
                                            entry.log_id.index
                                        )));
                                    }
                                }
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

    /// Whether a read failure describes a temporary condition rather than a broken snapshot: a lock
    /// held by something outside the leases, disk pressure, or a momentary I/O error. Those fail the
    /// build so it retries instead of panicking about a file that is only momentarily unreadable.
    /// Every other failure stays on the corruption path - a malformed image heals no retry either.
    fn is_transient_read_error(err: &rusqlite::Error) -> bool {
        matches!(
            err,
            rusqlite::Error::SqliteFailure(failure, _)
                if matches!(
                    failure.code,
                    rusqlite::ffi::ErrorCode::DatabaseBusy
                        | rusqlite::ffi::ErrorCode::DatabaseLocked
                        | rusqlite::ffi::ErrorCode::SystemIoFailure
                        | rusqlite::ffi::ErrorCode::DiskFull
                )
        )
    }

    /// Whether an error is a data condition SQLite reports through its constraint family - the
    /// daily user errors a COMMIT can carry for deferred foreign keys - rather than machinery like
    /// disk full or I/O trouble. Constraint errors roll their transaction back by themselves and
    /// are exactly what the live writer answers with an Err, so replay treats them the same way.
    fn is_user_condition(err: &rusqlite::Error) -> bool {
        matches!(
            err,
            rusqlite::Error::SqliteFailure(failure, _)
                if failure.code == rusqlite::ffi::ErrorCode::ConstraintViolation
        )
    }

    /// Applies one `Execute` statement inside the replay transaction.
    ///
    /// `raw_execute` is correct for this kind on both paths: a logged `Execute` whose statement
    /// returns rows fails the same way on the writer and here, so neither side leaves a trace of
    /// it. The row-returning kind has its own method below, because `raw_execute` steps exactly
    /// once and would roll a multi-row `INSERT ... RETURNING` back whole.
    fn apply_execute(txn: &Transaction<'_>, sql: &str, params: Params) -> Result<(), BuildError> {
        let mut stmt = txn
            .prepare_cached(sql)
            .map_err(|err| BuildError::Io(format!("replay preparing {sql}: {err}")))?;

        let positions = param_bind_positions(&stmt, params.len());
        for (i, param) in params.into_iter().enumerate() {
            let ctx = TransactionParamContext {
                txn,
                env: &mut TransactionEnv::default(),
            };
            let value = param
                .into_value_txn_ctx(ctx)
                .map_err(|err| BuildError::Io(format!("replay binding param on {sql}: {err}")))?;
            let pos = positions.as_ref().map_or(i + 1, |p| p[i]);
            stmt.raw_bind_parameter(pos, value)
                .map_err(|err| BuildError::Io(format!("replay binding param on {sql}: {err}")))?;
        }

        stmt.raw_execute()
            .map_err(|err| BuildError::Io(format!("replay execute {sql}: {err}")))?;
        Ok(())
    }

    /// Applies one `ExecuteReturning` statement inside the replay transaction.
    ///
    /// The writer answers this kind by stepping the statement through all of its rows, so the
    /// replay must do the same: stepping only once would land a fraction of a multi-row
    /// `INSERT ... RETURNING`, and `raw_execute` refuses row-returning statements outright, which
    /// would roll every such entry back whole and silently drop its rows from the snapshot. The
    /// values are discarded - the replay has no client to answer - but every row is stepped so the
    /// statement runs to completion exactly like on the live path.
    /// A row iteration error is returned to the entry handler, which rolls back that entry and
    /// moves on. Ignoring it would commit a boundary for a statement that did not finish.
    fn apply_execute_returning(
        txn: &Transaction<'_>,
        sql: &str,
        params: Params,
    ) -> Result<(), BuildError> {
        let mut stmt = txn
            .prepare_cached(sql)
            .map_err(|err| BuildError::Io(format!("replay preparing {sql}: {err}")))?;

        let positions = param_bind_positions(&stmt, params.len());
        for (i, param) in params.into_iter().enumerate() {
            let ctx = TransactionParamContext {
                txn,
                env: &mut TransactionEnv::default(),
            };
            let value = param
                .into_value_txn_ctx(ctx)
                .map_err(|err| BuildError::Io(format!("replay binding param on {sql}: {err}")))?;
            let pos = positions.as_ref().map_or(i + 1, |p| p[i]);
            stmt.raw_bind_parameter(pos, value)
                .map_err(|err| BuildError::Io(format!("replay binding param on {sql}: {err}")))?;
        }

        let mut rows = stmt.raw_query();
        loop {
            match rows.next() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(err) => {
                    return Err(BuildError::Io(format!(
                        "replay stepping returning statement {sql}: {err}"
                    )));
                }
            }
        }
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

            let positions = param_bind_positions(&stmt, params.len());
            for (i, param) in params.into_iter().enumerate() {
                let ctx = TransactionParamContext { txn, env: &mut env };
                let value = param.into_value_txn_ctx(ctx).map_err(|err| {
                    BuildError::Io(format!("replay binding transaction param on {sql}: {err}"))
                })?;
                let pos = positions.as_ref().map_or(i + 1, |p| p[i]);
                stmt.raw_bind_parameter(pos, value).map_err(|err| {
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

    /// Takes the exclusive sidecar `flock` of a snapshot without waiting, as the in-place build's
    /// guard.  Returns `None` only when a shared lease holds the file (`WouldBlock`), so the caller
    /// can pick a route that does not block behind a holder which releases only once the caller's
    /// own work is done. Every other failure propagates: an unopenable lease file or a filesystem
    /// without `flock` must fail the build loudly instead of silently downgrading it to a fresh
    /// copy, which would pay double storage on every rebuild while hiding the cause. The lock
    /// lives on `{name}.lock`, so the rebuild's own SQLite writes never contend with it.
    ///
    /// `flock` has no tokio equivalent: it needs a `std::fs::File`, and both opening the sidecar
    /// and calling `try_lock()` are blocking syscalls. They run inside `spawn_blocking` so the
    /// async executor is never blocked. `try_lock()` itself is `flock(LOCK_EX | LOCK_NB)` and
    /// returns `WouldBlock` immediately, but the file open before it is a blocking syscall,
    /// especially on Windows where the locking path differs from `flock`.
    async fn try_lock_exclusive_file(path: &str) -> Result<Option<SnapshotLock>, io::Error> {
        let path = path.to_string();
        task::spawn_blocking(move || Self::try_lock_exclusive_file_blocking(&path))
            .await
            .map_err(|err| io::Error::other(format!("lock task panicked: {err}")))?
    }

    /// Sync version of [`Self::try_lock_exclusive_file`] for callers already inside a
    /// `spawn_blocking` closure. Never call this from async context directly.
    fn try_lock_exclusive_file_blocking(path: &str) -> Result<Option<SnapshotLock>, io::Error> {
        let lock = Self::lease_file_blocking(path)?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(SnapshotLock(lock))),
            // The lock would block, so a shared streaming lease holds this snapshot.
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => Err(io::Error::other(format!(
                "locking snapshot lease {path}: {err}"
            ))),
        }
    }

    /// Copies one snapshot file to another with a plain file copy. A published snapshot is closed
    /// cleanly, its WAL checkpointed and gone, so the raw bytes are already a consistent standalone
    /// database, and copying the file neither opens the source nor disturbs its concurrent readers.
    pub(crate) async fn copy_snapshot_file(source: &str, dest: &str) -> Result<(), io::Error> {
        let source = source.to_string();
        let dest = dest.to_string();
        task::spawn_blocking(move || -> Result<(), io::Error> {
            let result = (|| -> Result<(), io::Error> {
                // A destination can be reused after a crash. Remove its old main file and every
                // SQLite sidecar before copying, otherwise opening the new copy can recover stale
                // WAL frames over the new page layout.
                super::remove_sqlite_files_blocking(Path::new(&dest), true)?;
                std::fs::copy(&source, &dest).map_err(|err| {
                    io::Error::other(format!("copy snapshot {source} to {dest}: {err}"))
                })?;
                // Make the copied bytes durable before the caller renames the file into place, so
                // even an empty replay window, which skips the rebuild fsync, publishes a complete
                // file.
                Self::sync_file_bytes_blocking(&dest).map_err(|err| {
                    io::Error::other(format!("sync copied snapshot {dest}: {err}"))
                })?;
                Ok(())
            })();
            if result.is_err() {
                let _ = super::remove_sqlite_files_blocking(Path::new(&dest), true);
            }
            result
        })
        .await
        .map_err(|err| io::Error::other(format!("copy task panicked: {err}")))?
    }

    /// Flushes a file's bytes to disk. Blocking: call only from inside `spawn_blocking`. Windows
    /// requires a writable handle to flush a file, the same rule `sync_file_data` in helpers and
    /// the writer's publish path follow, so the handle asks for write access there alone and stays
    /// read-only everywhere else.
    pub(crate) fn sync_file_bytes_blocking(path: &str) -> Result<(), io::Error> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(cfg!(windows))
            .open(path)
            .and_then(|file| file.sync_data())
    }

    /// fsyncs a directory, so a rename or a removal inside it survives a crash. Windows cannot open
    /// a directory handle through std at all - the open would fail with access denied - so there this
    /// is a no-op and the durability of folder entries rides on the file-level syncs, exactly like
    /// `atomic_file_switch` in helpers. Blocking: call only from inside `spawn_blocking`.
    pub(crate) fn fsync_dir_blocking(dir: &str) -> Result<(), io::Error> {
        #[cfg(unix)]
        StdFile::open(dir)?.sync_data()?;
        #[cfg(not(unix))]
        let _ = dir;
        Ok(())
    }

    /// Packs a streamed file handle and the boundary it carries into the snapshot openraft sends.
    pub(crate) fn snapshot_of(
        snapshot: LeasedSnapshot,
        meta: StateMachineData,
    ) -> SnapshotOf<TypeConfigSqlite, LeasedSnapshot> {
        Snapshot {
            meta: SnapshotMetaOf::<TypeConfigSqlite> {
                last_log_id: meta.last_applied_log_id,
                last_membership: meta.last_membership,
            },
            snapshot,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::Migration;
    use crate::store::state_machine::sqlite::param::Param;
    use openraft::EntryPayload;
    use openraft::impls::leader_id_adv::LeaderId;
    use openraft::type_config::alias::LogIdOf;

    fn entry(index: u64, query: QueryWrite) -> EntryOf<TypeConfigSqlite> {
        EntryOf::<TypeConfigSqlite> {
            log_id: LogIdOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 1u64,
                    node_id: 1u64,
                },
                index,
            },
            payload: EntryPayload::Normal(query),
        }
    }

    fn execute_entry(index: u64, sql: &str, params: Params) -> EntryOf<TypeConfigSqlite> {
        entry(
            index,
            QueryWrite::Execute(state_machine::Query {
                sql: std::borrow::Cow::Owned(sql.to_string()),
                params,
            }),
        )
    }

    fn returning_entry(index: u64, sql: &str) -> EntryOf<TypeConfigSqlite> {
        entry(
            index,
            QueryWrite::ExecuteReturning(state_machine::Query {
                sql: std::borrow::Cow::Owned(sql.to_string()),
                params: vec![],
            }),
        )
    }

    fn migration(id: u32, content: &str) -> Migration {
        Migration {
            id,
            name: format!("migration_{id}"),
            hash: format!("hash_{id}"),
            content: content.as_bytes().to_vec(),
        }
    }

    fn connection_with_references() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE child (
                 id INTEGER PRIMARY KEY,
                 parent_id INTEGER NOT NULL REFERENCES parent (id)
             );
             INSERT INTO parent (id, value) VALUES (1, 'kept');
             INSERT INTO child (id, parent_id) VALUES (10, 1);",
        )
        .unwrap();
        conn
    }

    fn database_fingerprint(conn: &rusqlite::Connection) -> (String, String, i64, i64, i64, i64) {
        let parent_sql = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'parent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let parent_value = conn
            .query_row("SELECT value FROM parent WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        let child_parent = conn
            .query_row("SELECT parent_id FROM child WHERE id = 10", [], |row| {
                row.get(0)
            })
            .unwrap();
        let parent_rows = conn
            .query_row("SELECT COUNT(*) FROM parent", [], |row| row.get(0))
            .unwrap();
        let child_rows = conn
            .query_row("SELECT COUNT(*) FROM child", [], |row| row.get(0))
            .unwrap();
        let migration_rows = conn
            .query_row("SELECT COUNT(*) FROM _migrations", [], |row| row.get(0))
            .unwrap();

        (
            parent_sql,
            parent_value,
            child_parent,
            parent_rows,
            child_rows,
            migration_rows,
        )
    }

    fn assert_replay_foreign_keys_healthy(conn: &rusqlite::Connection) {
        let enabled: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(enabled, 1);
        let violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
    }

    #[test]
    fn marked_migration_replay_matches_live_execution() {
        let mut live = connection_with_references();
        let mut replay = connection_with_references();
        let migration = migration(
            1,
            "-- foreign_keys = off\n\
             CREATE TABLE parent_new (id INTEGER PRIMARY KEY, value TEXT NOT NULL);\n\
             INSERT INTO parent_new (id, value) SELECT id, value FROM parent;\n\
             DROP TABLE parent;\n\
             ALTER TABLE parent_new RENAME TO parent;",
        );
        let log_entry = entry(9, QueryWrite::Migration(vec![migration.clone()]));
        let log_id = Some(log_entry.log_id);

        writer::migrate(&mut live, vec![migration], log_id).unwrap();
        SQLiteSnapshotBuilder::apply_chunk(
            &mut replay,
            vec![log_entry],
            &mut StoredMembershipOf::<TypeConfigSqlite>::default(),
            "test-id",
        )
        .unwrap();

        assert_eq!(database_fingerprint(&live), database_fingerprint(&replay));
        for conn in [&live, &replay] {
            assert_replay_foreign_keys_healthy(conn);
            let (hash, ts): (String, i64) = conn
                .query_row("SELECT hash, ts FROM _migrations WHERE id = 1", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!(hash, "hash_1");
            assert_eq!(ts, 9);
        }
    }

    #[test]
    fn marked_migration_violation_replay_matches_live_rollback() {
        let mut live = connection_with_references();
        let mut replay = connection_with_references();
        let migration = migration(
            1,
            "-- foreign_keys = off\n\
             CREATE TABLE migration_data (id INTEGER);\n\
             INSERT INTO migration_data VALUES (1);\n\
             DELETE FROM parent WHERE id = 1;",
        );
        let log_entry = entry(5, QueryWrite::Migration(vec![migration.clone()]));
        let log_id = Some(log_entry.log_id);

        assert!(writer::migrate(&mut live, vec![migration], log_id).is_err());
        SQLiteSnapshotBuilder::apply_chunk(
            &mut replay,
            vec![log_entry],
            &mut StoredMembershipOf::<TypeConfigSqlite>::default(),
            "test-id",
        )
        .unwrap();

        assert_eq!(database_fingerprint(&live), database_fingerprint(&replay));
        for conn in [&live, &replay] {
            let data_tables: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type = 'table' AND name = 'migration_data'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(data_tables, 0);
            assert_replay_foreign_keys_healthy(conn);
        }
    }

    #[test]
    fn marked_migration_transaction_control_replay_matches_live_rollback() {
        let mut live = connection_with_references();
        let mut replay = connection_with_references();
        let migration = migration(
            1,
            "-- foreign_keys = off\n\
             CREATE TABLE migration_data (id INTEGER);\n\
             COMMIT;\n\
             THIS IS NOT VALID SQL;",
        );
        let log_entry = entry(6, QueryWrite::Migration(vec![migration.clone()]));
        let log_id = Some(log_entry.log_id);

        let err = writer::migrate(&mut live, vec![migration], log_id).unwrap_err();
        assert!(err.to_string().contains("transaction control"));
        SQLiteSnapshotBuilder::apply_chunk(
            &mut replay,
            vec![log_entry],
            &mut StoredMembershipOf::<TypeConfigSqlite>::default(),
            "test-id",
        )
        .unwrap();

        assert_eq!(database_fingerprint(&live), database_fingerprint(&replay));
        for conn in [&live, &replay] {
            let data_tables: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type = 'table' AND name = 'migration_data'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(data_tables, 0);
            let migration_rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM _migrations", [], |row| row.get(0))
                .unwrap();
            assert_eq!(migration_rows, 0);
            assert_replay_foreign_keys_healthy(conn);
        }
    }

    #[test]
    fn unmarked_migration_replay_keeps_the_previous_failure_behavior() {
        let mut live = connection_with_references();
        let mut replay = connection_with_references();
        let migration = migration(
            1,
            "CREATE TABLE parent_new (id INTEGER PRIMARY KEY, value TEXT NOT NULL);\n\
             INSERT INTO parent_new (id, value) SELECT id, value FROM parent;\n\
             DROP TABLE parent;\n\
             ALTER TABLE parent_new RENAME TO parent;",
        );
        let log_entry = entry(3, QueryWrite::Migration(vec![migration.clone()]));
        let log_id = Some(log_entry.log_id);

        assert!(writer::migrate(&mut live, vec![migration], log_id).is_err());
        SQLiteSnapshotBuilder::apply_chunk(
            &mut replay,
            vec![log_entry],
            &mut StoredMembershipOf::<TypeConfigSqlite>::default(),
            "test-id",
        )
        .unwrap();

        assert_eq!(database_fingerprint(&live), database_fingerprint(&replay));
        assert_replay_foreign_keys_healthy(&live);
        assert_replay_foreign_keys_healthy(&replay);
    }

    #[test]
    fn returning_row_error_skips_the_boundary_and_continues() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS _metadata
             (
                 key  TEXT    NOT NULL
                     CONSTRAINT _metadata_pk
                         PRIMARY KEY,
                 data BLOB    NOT NULL
             )",
        )
        .unwrap();
        let mut membership = StoredMembershipOf::<TypeConfigSqlite>::default();

        // The third branch fails only after the first row has been returned. A swallowed row
        // error would stamp entry 1 and commit it, while the correct path rolls it back.
        let failing = returning_entry(
            1,
            "SELECT 1 AS id UNION ALL SELECT 2 AS id \
             UNION ALL SELECT abs(-9223372036854775808) AS id",
        );
        SQLiteSnapshotBuilder::apply_chunk(&mut conn, vec![failing], &mut membership, "test-id")
            .expect("a row iteration error must not fail the chunk");

        let count = |conn: &rusqlite::Connection, sql: &str| -> i64 {
            conn.query_row(sql, (), |row| row.get(0)).unwrap()
        };
        assert_eq!(
            count(&conn, "SELECT count(*) FROM _metadata"),
            0,
            "the failed returning entry must not commit a boundary"
        );

        let healthy = execute_entry(2, "INSERT INTO t (id) VALUES (7)", vec![]);
        SQLiteSnapshotBuilder::apply_chunk(&mut conn, vec![healthy], &mut membership, "test-id")
            .expect("the chunk must continue after the failed entry");
        assert_eq!(
            count(&conn, "SELECT count(*) FROM t"),
            1,
            "the later healthy entry still replays"
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM _metadata"),
            1,
            "only the healthy entry commits a boundary"
        );
    }

    /// A deferred foreign key violation is reported by SQLite at COMMIT time, not at the statement.
    /// It is a daily user error: the entry rolls back whole and the build moves on, exactly like
    /// the live writer answering an Err for a query that cannot succeed. Only machinery fails the
    /// build, so this test pins that a violating entry neither aborts the chunk nor leaves a trace.
    #[test]
    fn commit_time_constraint_violation_skips_the_entry_and_never_fails_the_build() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (
                 pid INTEGER NOT NULL REFERENCES parent (id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TABLE IF NOT EXISTS _metadata
             (
                 key  TEXT    NOT NULL
                     CONSTRAINT _metadata_pk
                         PRIMARY KEY,
                 data BLOB    NOT NULL
             )",
        )
        .unwrap();

        let entries = vec![
            execute_entry(1, "INSERT INTO child (pid) VALUES (99)", vec![]),
            execute_entry(2, "INSERT INTO parent (id) VALUES (1)", vec![]),
        ];
        let mut membership = StoredMembershipOf::<TypeConfigSqlite>::default();

        SQLiteSnapshotBuilder::apply_chunk(&mut conn, entries, &mut membership, "test-id")
            .expect("a user query error must never fail the build");

        let count = |sql: &str| -> i64 { conn.query_row(sql, (), |row| row.get(0)).unwrap() };
        assert_eq!(
            count("SELECT count(*) FROM child"),
            0,
            "the deferred FK violation rolled back whole"
        );
        assert_eq!(
            count("SELECT count(*) FROM parent"),
            1,
            "the healthy entry of the same chunk committed"
        );
        assert_eq!(
            count("SELECT count(*) FROM _metadata"),
            1,
            "only the committed entry stamped its boundary"
        );
    }

    /// A `StmtOutput` param on a plain execute cannot resolve outside a transaction: binding fails
    /// as an error, the entry transaction rolls back whole and the chunk moves on - never a panic.
    /// Pins the behavior the old `# Panics` block of `apply_chunk` wrongly claimed for it.
    #[test]
    fn stmt_output_param_on_execute_rolls_back_and_continues() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS _metadata
             (
                 key  TEXT    NOT NULL
                     CONSTRAINT _metadata_pk
                         PRIMARY KEY,
                 data BLOB    NOT NULL
             )",
        )
        .unwrap();

        let entries = vec![
            execute_entry(
                1,
                "INSERT INTO t (id) VALUES ($1)",
                vec![Param::StmtOutputNamed(0, "col".into())],
            ),
            execute_entry(2, "INSERT INTO t (id) VALUES (7)", vec![]),
        ];
        let mut membership = StoredMembershipOf::<TypeConfigSqlite>::default();

        SQLiteSnapshotBuilder::apply_chunk(&mut conn, entries, &mut membership, "test-id")
            .expect("a StmtOutput param on a plain execute must never panic the build");

        let count = |sql: &str| -> i64 { conn.query_row(sql, (), |row| row.get(0)).unwrap() };
        assert_eq!(
            count("SELECT count(*) FROM t"),
            1,
            "only the healthy entry of the chunk landed"
        );
        assert_eq!(
            count("SELECT count(*) FROM _metadata"),
            1,
            "the failed entry wrote no boundary row"
        );
    }

    /// The receive file of a peer stream survives a sweep while staged debris goes. An install
    /// validates and restores its received file before it takes the folder lock, so a build
    /// sweeping can meet a live stream writing into it, and deleting that file would make the next
    /// chunk re-create it and lose the head of the received snapshot. The WAL sidecars of a staged
    /// `{uuid}~` copy that never published go with their base, while the sidecar of a live snapshot
    /// stays for crash recovery.
    #[tokio::test]
    async fn sweep_keeps_the_receive_file_and_reaps_debris() {
        let dir = std::env::temp_dir().join(format!("hiqlite-sweep-{}", Uuid::now_v7()));
        fs::create_dir_all(&dir).await.unwrap();
        let published = Uuid::now_v7().to_string();
        let live = Uuid::now_v7().to_string();
        fs::write(dir.join(SNAPSHOT_RECEIVE_FILE), b"stream head")
            .await
            .unwrap();
        fs::write(dir.join(&published), b"published snapshot")
            .await
            .unwrap();
        fs::write(dir.join("aborted-publish.tmp"), b"debris")
            .await
            .unwrap();
        // The staged copy of a crashed fresh-copy build and its sidecars: none of it ever
        // published, so all three are debris.
        fs::write(dir.join(format!("{published}~")), b"staged copy")
            .await
            .unwrap();
        fs::write(dir.join(format!("{published}~-wal")), b"staged wal")
            .await
            .unwrap();
        fs::write(dir.join(format!("{published}~-shm")), b"staged shm")
            .await
            .unwrap();
        // A WAL sidecar of a live snapshot stays: opening the snapshot in read-write mode recovers
        // and deletes it, which is exactly what a crashed build needs.
        fs::write(dir.join(&live), b"live snapshot").await.unwrap();
        fs::write(dir.join(format!("{live}-wal")), b"live wal")
            .await
            .unwrap();

        SQLiteSnapshotBuilder::sweep(dir.to_str().unwrap()).await;

        assert!(
            fs::metadata(dir.join(SNAPSHOT_RECEIVE_FILE)).await.is_ok(),
            "the receive file of a peer stream must survive the sweep"
        );
        assert!(
            fs::metadata(dir.join(&published)).await.is_ok(),
            "a UUID snapshot is not debris"
        );
        assert!(
            fs::metadata(dir.join("aborted-publish.tmp")).await.is_err(),
            "staged debris of an aborted operation must go"
        );
        assert!(
            fs::metadata(dir.join(format!("{published}~")))
                .await
                .is_err(),
            "the staged copy of a crashed build must go"
        );
        assert!(
            fs::metadata(dir.join(format!("{published}~-wal")))
                .await
                .is_err(),
            "the WAL sidecar of a never-published staged copy must go"
        );
        assert!(
            fs::metadata(dir.join(format!("{published}~-shm")))
                .await
                .is_err(),
            "the shm sidecar of a never-published staged copy must go"
        );
        assert!(
            fs::metadata(dir.join(&live)).await.is_ok(),
            "a live snapshot survives the sweep"
        );
        assert!(
            fs::metadata(dir.join(format!("{live}-wal"))).await.is_ok(),
            "the WAL sidecar of a live snapshot stays for crash recovery"
        );

        let _ = fs::remove_dir_all(&dir).await;
    }

    /// The exclusive lease guard tells a held lease from a broken one: a shared streaming lease
    /// yields `None` so the build degrades to a fresh copy, while an unopenable lease file fails
    /// the build loudly instead of silently copying.
    #[tokio::test]
    async fn exclusive_lease_guard_tells_held_from_broken() {
        let dir = std::env::temp_dir().join(format!("hiqlite-lease-{}", Uuid::now_v7()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("snapshot").to_string_lossy().into_owned();
        fs::write(&path, b"").await.unwrap();

        // A shared lease holds the snapshot: the guard reports it as held, never as a failure.
        let lease = SQLiteSnapshotBuilder::publish_lease(&path).await.unwrap();
        let held = SQLiteSnapshotBuilder::try_lock_exclusive_file(&path)
            .await
            .expect("a held lease must not fail the guard");
        assert!(held.is_none(), "a shared streaming lease reads as held");
        drop(lease);

        // An unopenable lease file fails loudly instead of degrading to a fresh copy.
        let broken_path = dir.join("broken").to_string_lossy().into_owned();
        fs::write(&broken_path, b"").await.unwrap();
        fs::create_dir(SQLiteSnapshotBuilder::lease_path(&broken_path))
            .await
            .unwrap();
        let broken = SQLiteSnapshotBuilder::try_lock_exclusive_file(&broken_path).await;
        assert!(
            broken.is_err(),
            "an unopenable lease file must fail the build: {broken:?}"
        );

        let _ = fs::remove_dir_all(&dir).await;
    }

    /// A momentary read failure on the boundary row is not absence: it propagates so the build
    /// fails and can retry, instead of panicking about a snapshot that is only momentarily locked.
    #[test]
    fn transient_read_error_on_the_boundary_row_fails_the_build() {
        use std::time::Duration;

        let path = std::env::temp_dir().join(format!("hiqlite-base-meta-{}.db", Uuid::now_v7()));
        let path_str = path.to_str().unwrap();
        let maker = rusqlite::Connection::open(path_str).unwrap();
        maker
            .execute_batch(
                "CREATE TABLE user_table (id INTEGER PRIMARY KEY);
                 CREATE TABLE _metadata
                 (
                     key  TEXT    NOT NULL
                         CONSTRAINT _metadata_pk
                             PRIMARY KEY,
                     data BLOB    NOT NULL
                 )",
            )
            .unwrap();
        drop(maker);

        // A second connection holds the file exclusively, so the build-side read meets SQLITE_BUSY.
        let locker = rusqlite::Connection::open(path_str).unwrap();
        locker.execute("BEGIN EXCLUSIVE", ()).unwrap();

        let mut reader = rusqlite::Connection::open(path_str).unwrap();
        reader.busy_timeout(Duration::from_millis(50)).unwrap();

        let result = SQLiteSnapshotBuilder::read_base_meta(&reader, path_str);
        assert!(
            matches!(result, Err(BuildError::Io(_))),
            "a locked boundary row must fail the build retryably: {result:?}"
        );

        drop(locker);
        let _ = std::fs::remove_file(path_str);
    }
}
