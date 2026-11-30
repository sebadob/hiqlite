//! The incremental snapshot builder: building the node's single snapshot in place.
//!
//! A build never touches the live database. It opens the latest snapshot file, fetches the log
//! window between the boundary recorded inside that file and the position Raft acknowledged for
//! this build from the log store, replays the window with its own compact apply loop (reusing the
//! writer's helper functions for pragmas, parameter binding, metadata and migrations, never the
//! writer's hot loop), and vacuums the file when done. The whole window plus the new `_metadata`
//! row commit in one transaction, so every observable state of the file is a consistent snapshot:
//! a crash in the middle rolls back to the previous boundary, which is exactly the metadata the
//! file still carries.
//!
//! All builds, the writer's full snapshot publish, a snapshot install and the streaming lease of
//! an open snapshot file serialize on one exclusive `flock` on `snapshots/build.lock`.

use crate::dto::DtoEntryCodec;
use crate::helpers::deserialize_serde;
use crate::store::state_machine::sqlite::TypeConfigSqlite;
use crate::store::state_machine::sqlite::state_machine::{
    self, Params, QueryWrite, StateMachineData, StateMachineSqlite,
};
use crate::store::state_machine::sqlite::transaction_env::{
    TransactionEnv, TransactionParamContext,
};
use crate::store::state_machine::sqlite::writer;
use hiqlite_wal::LogStoreReader;
use openraft::storage::RaftLogReader;
use openraft::type_config::alias::{EntryOf, StoredMembershipOf};
use rusqlite::Transaction;
use rusqlite::types::Value;
use std::fs::File as StdFile;
use std::io;
use std::path::Path;
use std::thread;
use std::time::Duration;
use tokio::task;
use tokio::time::sleep;
use tracing::{error, info, warn};

/// Log entries fetched and replayed per log-store read.
const FETCH_CHUNK: u64 = 2048;

/// A snapshot build is queued behind a running build, not failed, so it waits on the build lock.
const LOCK_WAIT_LOG_EVERY: Duration = Duration::from_secs(30);

/// Errors of an incremental build, told apart by what the caller can do about them.
#[derive(Debug)]
pub enum IncrementalError {
    /// One log entry failed to replay.  The transaction of that entry rolled back whole, so the
    /// file sits at its last committed boundary together with a matching `_metadata` row:
    /// publishing the file as it is yields a consistent snapshot.
    Entry { index: u64, reason: String },
    /// The log window behind the snapshot is not fully in the log store; the caller falls back to
    /// the full snapshot procedure.
    LogWindow(String),
    /// A plain I/O failure of the build itself; the file is untouched or transaction-rolled-back.
    Io(String),
}

impl IncrementalError {
    /// Turns a failing entry application into the entry-boundary error, keeping the reason text.
    fn with_entry(self, index: u64) -> Self {
        match self {
            Self::Io(reason) | Self::LogWindow(reason) => Self::Entry { index, reason },
            err @ Self::Entry { .. } => err,
        }
    }
}

impl From<io::Error> for IncrementalError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl std::fmt::Display for IncrementalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Entry { index, reason } => {
                write!(f, "replaying log entry {index} failed: {reason}")
            }
            Self::LogWindow(reason) => write!(f, "log window unusable: {reason}"),
            Self::Io(reason) => write!(f, "incremental build I/O: {reason}"),
        }
    }
}

/// The outcome of one incremental build attempt.
#[derive(Debug)]
pub enum BuildOutcome {
    /// The snapshot file was rebuilt in place and opened under a shared streaming lease.
    Built {
        lease: tokio::fs::File,
        meta: StateMachineData,
    },
    /// The file was not touched; the caller must fall back to the full snapshot procedure.
    Fallback { reason: String },
}

/// The `snapshots/build.lock` file, the one lock that serializes everything that can mutate the
/// snapshot folder: an incremental build, a writer publish, a snapshot install, and a backup
/// publish.
pub(crate) struct BuildLock;

impl BuildLock {
    /// The lock file of a snapshots folder.
    pub(crate) fn path(path_snapshots: &str) -> String {
        format!("{path_snapshots}/build.lock")
    }

    /// Opens the build lock file, ready to be locked.
    pub(crate) fn open(path_lock: &str) -> Result<std::fs::File, io::Error> {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path_lock)
            .map_err(|err| io::Error::other(format!("open build lock {path_lock}: {err}")))
    }

    /// Takes the exclusive lock from a plain (blocking) thread, for the writer's own publish
    /// operations.
    ///
    /// The writer thread must never block indefinitely, so this polls with a deadline and then
    /// panics loudly: the only way to hold the lock that long is a build task stuck in a
    /// non-fatal loop, which is an unrecoverable situation.
    ///
    /// # Panics
    /// If the lock is not free within the deadline.
    pub(crate) fn acquire_blocking(
        file: &std::fs::File,
        path_lock: &str,
        timeout: Duration,
    ) -> std::io::Result<()> {
        let start = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if start.elapsed() > timeout {
                        panic!("build lock {path_lock} is still held after {timeout:?}");
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(std::fs::TryLockError::Error(err)) if is_would_block(&err) => {
                    if start.elapsed() > timeout {
                        panic!(
                            "build lock {path_lock} is held longer than {timeout:?}; a snapshot \
                            build must be stuck - refusing to publish on top of it"
                        );
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
        }
    }
}

/// Builds the latest snapshot in place up to the position `ack_meta` describes.
///
/// Any precondition failure (no snapshot, unreadable metadata, a purged log window) returns
/// [`BuildOutcome::Fallback`] with the reason; the snapshot file is left untouched. I/O errors on
/// the build itself are real errors and returned as such.
pub(crate) async fn build(
    log_reader: &mut LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>,
    path_snapshots: &str,
    ack_meta: StateMachineData,
) -> Result<BuildOutcome, IncrementalError> {
    let name = latest_snapshot(path_snapshots, None)
        .await
        .expect("the caller checked the snapshot exists");
    let path_snapshot = format!("{path_snapshots}/{name}");

    let open_path = path_snapshot.clone();
    let conn =
        task::spawn_blocking(move || open_build_conn(&open_path).map_err(IncrementalError::from))
            .await
            .map_err(|err| IncrementalError::Io(format!("build task panicked: {err}")))??;

    let base_meta = read_base_meta(&conn, &path_snapshot)?;
    let base_boundary = base_meta.last_applied_log_id;
    let start_membership = base_meta.last_membership;

    let last_applied = ack_meta.last_applied_log_id;
    let ack_membership = ack_meta.last_membership;
    let boundary = last_applied.map_or(0, |log_id| log_id.index);
    let window_start = base_boundary.map_or(1, |log_id| log_id.index + 1);
    if window_start > boundary {
        return Ok(BuildOutcome::Fallback {
            reason: format!(
                "snapshot boundary {:?} is ahead of the acknowledged build position {:?}; a \
                snapshot this node built is newer than its own log",
                base_boundary, last_applied
            ),
        });
    }

    let from = base_boundary.map_or(1, |log_id| log_id.index + 1);
    let entries = fetch_window(log_reader, from, boundary).await?;
    if entries.is_empty() && base_boundary != last_applied {
        return Ok(BuildOutcome::Fallback {
            reason: format!(
                "log window {from}..={boundary} is empty but the snapshot boundary {:?} differs \
                from the acknowledged position {:?}",
                base_boundary, last_applied
            ),
        });
    }

    let entry_count = entries.len();
    let path_for_sync = path_snapshot.clone();
    // The boundary the rebuilt file carries: the acknowledged position and membership, and this
    // file as its own snapshot id - a snapshot must never claim another file as its own.
    let final_meta = StateMachineData {
        last_applied_log_id: last_applied,
        last_membership: ack_membership,
        // A snapshot never claims another file as its own.
        last_snapshot_id: Some(name.clone()),
    };
    let final_meta = task::spawn_blocking(move || {
        let mut conn = conn;
        // One transaction per log entry, each carrying its own `_metadata` update: the unit of
        // atomicity is one entry, exactly like on the live writer, so a replay can never produce
        // a state the live database never had.
        apply_window(&mut conn, entries, start_membership, name)?;

        // The window's final boundary commits in a transaction of its own: the acknowledged
        // position and membership, the same values the live apply of the boundary entry left.
        let txn = conn
            .transaction()
            .map_err(|err| io::Error::other(format!("opening boundary transaction: {err}")))?;
        writer::persist_metadata(&txn, &final_meta)
            .map_err(|err| io::Error::other(format!("persisting boundary metadata: {err}")))?;
        txn.commit()
            .map_err(|err| io::Error::other(format!("committing boundary metadata: {err}")))?;

        conn.execute("VACUUM main", ()).map_err(|err| {
            io::Error::other(format!("vacuuming snapshot after in-place replay: {err}"))
        })?;
        if let Err(err) = conn.execute("PRAGMA optimize", []) {
            warn!("Error during 'PRAGMA optimize' on snapshot rebuild: {err}");
        }

        drop(conn);

        // The file itself and its directory entry must be on disk before the build is reported
        // as done.
        StdFile::open(&path_for_sync)?.sync_data()?;
        if let Some(parent) = Path::new(&path_for_sync).parent() {
            StdFile::open(parent)?.sync_data()?;
        }
        // The acknowledged boundary is the file's new boundary; it travels home with the task.
        Ok::<StateMachineData, IncrementalError>(final_meta)
    })
    .await
    .map_err(|err| IncrementalError::Io(format!("build task panicked: {err}")))??;

    info!("Incremental snapshot rebuilt in place: {entry_count} entries, up to {last_applied:?}");

    let lease = publish_lease(&path_snapshot).await?;
    Ok(BuildOutcome::Built {
        lease,
        meta: final_meta,
    })
}

/// Removes every snapshot file except the one a classic publish just wrote: a `VACUUM INTO`
/// publish makes every older snapshot file obsolete on the spot, so the folder stays at its
/// single latest file without waiting for a snapshot install to clean up.
pub(crate) fn cleanup_after_publish(path_published: &Path) {
    let Some(dir) = path_published.parent() else {
        return;
    };
    let keep = match path_published.file_name().and_then(|n| n.to_str()) {
        Some(name) => name,
        None => return,
    };
    let Ok(list) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in list.flatten() {
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        // A file belongs to the chain if its own name - or the name of the snapshot it copies,
        // like the classic twin publish `{name}-classic` - parses as a snapshot id.
        let stem = Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let is_snapshot = uuid::Uuid::parse_str(name).is_ok()
            || (name != stem && uuid::Uuid::parse_str(stem).is_ok());
        if name == keep || !is_snapshot {
            continue;
        }
        info!("Removing superseded snapshot file '{name}' after publish");
        if let Err(err) = std::fs::remove_file(entry.path()) {
            error!("Error removing superseded snapshot '{name}': {err}");
        }
    }
}

/// Deletes every snapshot file older than the one a snapshot install just published, keeping the
/// node on its single latest snapshot.
pub(crate) async fn delete_old_snapshots(path_snapshots: &str, keep_name: &str) {
    let mut list = match tokio::fs::read_dir(path_snapshots).await {
        Ok(list) => list,
        Err(err) => {
            warn!("Error reading snapshots dir while cleaning installs: {err:?}");
            return;
        }
    };

    loop {
        let entry = match list.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(err) => {
                warn!("Error reading directory entries while cleaning installs: {err:?}");
                break;
            }
        };
        let file_name = entry.file_name();
        let name = file_name.to_str().unwrap_or("UNKNOWN");
        if name == keep_name || uuid::Uuid::parse_str(name).is_err() {
            continue;
        }
        info!("Removing superseded snapshot {name} after install");
        if let Err(err) = tokio::fs::remove_file(entry.path()).await {
            error!("Error removing superseded snapshot {name}: {err}");
        }
    }
}

/// Returns the file name (a UUID v7) of the node's single latest snapshot, or `None`.
pub(crate) async fn latest_snapshot(path_snapshots: &str, prefix: Option<&str>) -> Option<String> {
    let mut list = match tokio::fs::read_dir(path_snapshots).await {
        Ok(list) => list,
        Err(err) => {
            warn!("Error reading snapshots dir: {err:?}");
            return None;
        }
    };

    let mut snapshot_id: Option<uuid::Uuid> = None;
    loop {
        let entry = match list.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(err) => {
                warn!("Error reading directory entries: {err:?}");
                break;
            }
        };
        let file_name = entry.file_name();
        let name = file_name.to_str().unwrap_or("UNKNOWN");
        let stripped = match prefix {
            Some(prefix) => match name.strip_prefix(prefix) {
                Some(stripped) => stripped,
                None => continue,
            },
            None => name,
        };
        let Ok(id) = uuid::Uuid::parse_str(stripped) else {
            continue;
        };
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if meta.is_dir() {
            warn!("Invalid folder in snapshots dir: {}", name);
            continue;
        }
        if snapshot_id.is_none_or(|curr| id > curr) {
            snapshot_id = Some(id);
        }
    }

    snapshot_id.map(|id| id.to_string())
}

/// Opens a snapshot file for reading under a shared `flock`, as the streaming lease openraft
/// receives from `build_snapshot()` and `get_current_snapshot()`.
///
/// While the lease is alive, every build, publish and install blocks on the exclusive build lock,
/// so a file that is being streamed to a peer is never mutated.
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

/// Waits until the exclusive build lock is ours.
///
/// A build is never failed by a busy lock: snapshot builds are queued, and a writer publish holds
/// the lock only for the microseconds of its atomic rename.
pub(crate) async fn acquire_build_lock(path_lock: &str) -> std::io::Result<std::fs::File> {
    let path = path_lock.to_string();
    let file = task::spawn_blocking(move || BuildLock::open(&path)).await??;

    let mut logged = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                sleep(LOCK_WAIT_LOG_EVERY).await;
            }
            Err(std::fs::TryLockError::Error(err)) if is_would_block(&err) => {
                if !logged {
                    info!("Snapshot build is waiting for the exclusive build lock: {err}");
                    logged = true;
                }
                sleep(LOCK_WAIT_LOG_EVERY).await;
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
}

/// Removes debris a crashed operation left in the snapshot folder: the `temp` file of an aborted
/// install and the staged `.tmp` of an aborted publish. A running build holds the exclusive lock,
/// so there is never a live operation to race against.
pub(crate) async fn sweep(path_snapshots: &str, prefix: Option<&str>) {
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
        let file_name = entry.file_name();
        let name = file_name.to_str().unwrap_or("UNKNOWN");
        let stripped = match prefix {
            Some(prefix) => match name.strip_prefix(prefix) {
                Some(stripped) => stripped,
                None => {
                    if let Err(err) = tokio::fs::remove_file(entry.path()).await {
                        error!("Error sweeping '{}' from snapshots dir: {err}", name);
                    }
                    continue;
                }
            },
            None => name,
        };
        let is_uuid = uuid::Uuid::parse_str(stripped).is_ok();
        // A WAL sidecar is not debris: opening the snapshot in read-write mode recovers and
        // deletes it, which is exactly what a crashed build needs.
        let is_wal_sidecar = name.len() > 4 && name[name.len() - 4..] == *"-wal";
        if is_uuid || is_wal_sidecar {
            continue;
        }
        info!("Sweeping '{}' from the snapshots folder", name);
        if let Err(err) = tokio::fs::remove_file(entry.path()).await {
            error!("Error sweeping '{}' from snapshots dir: {err}", name);
        }
    }
}

/// Reads the boundary a snapshot file currently carries out of its `_metadata` table.
fn read_base_meta(
    conn: &rusqlite::Connection,
    path_snapshot: &str,
) -> Result<StateMachineData, IncrementalError> {
    let bytes = conn
        .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |row| {
            let bytes: Vec<u8> = row.get(0)?;
            Ok(bytes)
        })
        .map_err(|err| {
            IncrementalError::Io(format!(
                "reading _metadata from snapshot {path_snapshot}: {err}"
            ))
        })?;

    deserialize_serde::<StateMachineData>(&bytes).map_err(|err| {
        IncrementalError::Io(format!(
            "deserializing _metadata from snapshot {path_snapshot}: {err}"
        ))
    })
}

/// Fetches all log entries with index `from..=until` from the log store, in index order.
///
/// A WAL whose first entry in a chunk is ahead of the requested index has a purged gap: its
/// answer cannot cover the window, and a gap makes an incremental build impossible, so it is an
/// error the caller turns into a fallback.
async fn fetch_window(
    log_reader: &mut LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>,
    from: u64,
    until: u64,
) -> Result<Vec<EntryOf<TypeConfigSqlite>>, IncrementalError> {
    let mut res = Vec::new();
    let mut cursor = from;

    while cursor <= until {
        let chunk_end = cursor.saturating_add(FETCH_CHUNK - 1).min(until);
        let chunk = log_reader
            .try_get_log_entries(cursor..=chunk_end)
            .await
            .map_err(|err| {
                io::Error::other(format!(
                    "reading log window {cursor}..={chunk_end} from the log store: {err}"
                ))
            })?;

        if chunk.is_empty() {
            return Err(IncrementalError::LogWindow(format!(
                "log store holds nothing for {cursor}..={chunk_end} while the snapshot window \
                reaches {until}; refusing to build a partial snapshot"
            )));
        }
        if chunk[0].log_id.index != cursor {
            return Err(IncrementalError::LogWindow(format!(
                "log store answers {}..={chunk_end} starting at {}; the log window behind this \
                snapshot has a gap",
                cursor, chunk[0].log_id.index
            )));
        }
        // The chunk is consumed whole: every entry moves into the window, owned, in index order.
        let mut expect = cursor;
        for entry in chunk {
            if entry.log_id.index != expect {
                return Err(IncrementalError::LogWindow(format!(
                    "log window gap at index {expect} (got {})",
                    entry.log_id.index
                )));
            }
            expect += 1;
            res.push(entry);
        }
        cursor = expect;
    }

    Ok(res)
}

/// Replays one fetched log window on the open snapshot connection, exactly one transaction per
/// log entry.
///
/// Each entry that writes applies its statements in a transaction of its own, updates `_metadata`
/// to that entry's log id inside the same transaction, and commits.  This is the live writer's
/// unit of atomicity: an entry is all of it or none of it, so a replay can never produce a state
/// the live database never had, a failure rolls back exactly the failing entry, and a crash
/// mid-window leaves the file at its last committed entry with a matching `_metadata` row that a
/// restart resumes from.
///
/// Entries that write nothing (`RTT`, `Backup`, `Blank`, `Membership`) touch no DB, exactly like
/// on the writer: the boundary advances with the next write entry's metadata commit, the same
/// lazy advance the live writer does.
///
/// # Panics
/// On a `Param::StmtOutput` outside a transaction, mirroring the writer's behavior for a
/// statement shape that can never legally reach the log.
fn apply_window(
    conn: &mut rusqlite::Connection,
    entries: Vec<EntryOf<TypeConfigSqlite>>,
    start_membership: StoredMembershipOf<TypeConfigSqlite>,
    snapshot_id: String,
) -> Result<(), IncrementalError> {
    // The membership the entry commits carry: the snapshot's own membership, advanced by every
    // membership entry inside the window, exactly like the live writer advances its in-memory
    // metadata.
    let mut membership = start_membership;
    for entry in entries {
        let log_id = Some(entry.log_id);
        // The payload moves out of the entry; from here on every statement, parameter and
        // migration runs on owned data.
        match entry.payload {
            // No DB write: the boundary advances with the next write entry's commit.
            openraft::EntryPayload::Blank => {}
            openraft::EntryPayload::Membership(m) => {
                membership = StoredMembershipOf::<TypeConfigSqlite>::new(log_id, m);
            }
            openraft::EntryPayload::Normal(query) => match query {
                QueryWrite::RTT | QueryWrite::Backup(_) => {}
                QueryWrite::Migration(migrations) => {
                    // Mirrors the writer: `migrate` panics on an inconsistent DB, and a DB-level
                    // failure is a replay failure this build must not swallow.
                    writer::migrate(conn, migrations, log_id).map_err(|err| {
                        IncrementalError::Entry {
                            index: entry.log_id.index,
                            reason: format!("replaying migration entry: {err}"),
                        }
                    })?;
                }
                QueryWrite::Execute(_)
                | QueryWrite::ExecuteReturning(_)
                | QueryWrite::Transaction(_)
                | QueryWrite::Batch(_) => {
                    // One entry, one transaction, one `_metadata` update, one commit.
                    let txn = conn.transaction().map_err(|err| {
                        io::Error::other(format!(
                            "opening replay transaction for entry {}: {err}",
                            entry.log_id.index
                        ))
                    })?;

                    let apply_res = match query {
                        QueryWrite::Execute(q) | QueryWrite::ExecuteReturning(q) => {
                            let state_machine::Query { sql, params } = q;
                            apply_execute(&txn, &sql, params)
                        }
                        QueryWrite::Transaction(queries) => apply_transaction(&txn, queries),
                        QueryWrite::Batch(sql) => apply_batch(&txn, &sql),
                        QueryWrite::Migration(_) | QueryWrite::RTT | QueryWrite::Backup(_) => {
                            unreachable!("matched by the enclosing arms")
                        }
                    };
                    if let Err(err) = apply_res {
                        // The entry transaction is dropped uncommitted: it rolls back whole.
                        drop(txn);
                        return Err(err.with_entry(entry.log_id.index));
                    }

                    let meta = StateMachineData {
                        last_applied_log_id: log_id,
                        last_membership: membership.clone(),
                        // Every commit carries the file's own id: mid-rebuild, the published
                        // file never claims a foreign snapshot.
                        last_snapshot_id: Some(snapshot_id.clone()),
                    };
                    writer::persist_metadata(&txn, &meta)
                        .map_err(|err| IncrementalError::Io(err.to_string()))?;
                    txn.commit().map_err(|err| {
                        IncrementalError::Io(format!(
                            "committing replay transaction for entry {}: {err}",
                            entry.log_id.index
                        ))
                    })?;
                }
            },
        }
    }
    Ok(())
}

/// Applies one `Execute` / `ExecuteReturning` statement inside the replay transaction.
fn apply_execute(txn: &Transaction<'_>, sql: &str, params: Params) -> Result<(), IncrementalError> {
    let mut stmt = txn
        .prepare_cached(sql)
        .map_err(|err| IncrementalError::Io(format!("replay preparing {sql}: {err}")))?;

    for (idx, param) in params.into_iter().enumerate() {
        let ctx = TransactionParamContext {
            txn,
            env: &mut TransactionEnv::default(),
        };
        let value = param
            .into_sql_txn_ctx(ctx)
            .map_err(|err| IncrementalError::Io(format!("replay binding param on {sql}: {err}")))?;
        stmt.raw_bind_parameter(idx + 1, value)
            .map_err(|err| IncrementalError::Io(format!("replay binding param on {sql}: {err}")))?;
    }

    stmt.raw_execute()
        .map_err(|err| IncrementalError::Io(format!("replay execute {sql}: {err}")))?;
    Ok(())
}

/// Applies one `Transaction` entry inside the replay transaction.
///
/// Statement outputs are collected exactly like the writer collects them inside a transaction, so
/// `Param::StmtOutput` binds to the same values on a replayed cluster as on the live one.
fn apply_transaction(
    txn: &Transaction<'_>,
    queries: Vec<state_machine::Query>,
) -> Result<(), IncrementalError> {
    let mut env = TransactionEnv::default();

    for (stmt_index, state_machine::Query { sql, params }) in queries.into_iter().enumerate() {
        let mut stmt = txn.prepare_cached(sql.as_ref()).map_err(|err| {
            IncrementalError::Io(format!("replay preparing transaction stmt {sql}: {err}"))
        })?;

        for (idx, param) in params.into_iter().enumerate() {
            let ctx = TransactionParamContext { txn, env: &mut env };
            let value = param.into_sql_txn_ctx(ctx).map_err(|err| {
                IncrementalError::Io(format!("replay binding transaction param on {sql}: {err}"))
            })?;
            stmt.raw_bind_parameter(idx + 1, value).map_err(|err| {
                IncrementalError::Io(format!("replay binding transaction param on {sql}: {err}"))
            })?;
        }

        if stmt.column_count() > 0 {
            // The statement is observable: record its first row for `Param::StmtOutput` lookups,
            // exactly like the writer's transaction path.
            let column_count = stmt.column_count();
            let mut rows = stmt.raw_query();
            if let Some(row) = rows.next().map_err(|err| {
                IncrementalError::Io(format!("replay stepping observable stmt {sql}: {err}"))
            })? {
                let mut first_row: Vec<Value> = Vec::with_capacity(column_count);
                for col_index in 0..column_count {
                    let value = row.get(col_index).map_err(|err| {
                        IncrementalError::Io(format!(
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
                            return Err(IncrementalError::Io(format!(
                                "replay draining observable stmt {sql}: {err}"
                            )));
                        }
                    }
                }
                env.push_observable_stmt(stmt_index, sql.clone(), first_row);
            }
        } else {
            stmt.raw_execute().map_err(|err| {
                IncrementalError::Io(format!("replay executing transaction stmt {sql}: {err}"))
            })?;
        }
    }

    Ok(())
}

/// Applies one `Batch` entry inside the replay transaction.
fn apply_batch(txn: &Transaction<'_>, sql: &str) -> Result<(), IncrementalError> {
    use rusqlite::fallible_iterator::FallibleIterator;

    let mut batch = rusqlite::Batch::new(txn, sql);
    while let Some(mut stmt) = batch
        .next()
        .map_err(|err| IncrementalError::Io(format!("replay iterating batch: {err}")))?
    {
        stmt.execute([])
            .map_err(|err| IncrementalError::Io(format!("replay executing batch stmt: {err}")))?;
    }
    Ok(())
}

/// The write-connection setup a build runs on the snapshot file: the writer's pragmas, the
/// panicking guards for non-deterministic functions, and `synchronous=FULL`, because snapshot
/// durability matters more than the microseconds the writer gains from `OFF`.
pub(crate) fn open_build_conn(path_snapshot: &str) -> Result<rusqlite::Connection, io::Error> {
    let conn = rusqlite::Connection::open_with_flags(
        path_snapshot,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .map_err(|err| io::Error::other(format!("open snapshot for build: {err}")))?;
    // A build connection runs a single window and never needs the writer's statement cache
    // tuning, so rusqlite's default cache capacity is fine here.
    StateMachineSqlite::apply_pragmas(&conn, false, 0)
        .map_err(|err| io::Error::other(format!("apply pragmas on snapshot build conn: {err}")))?;
    StateMachineSqlite::overwrite_non_det_fns(&conn);
    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(|err| io::Error::other(format!("set synchronous on build conn: {err}")))?;
    Ok(conn)
}

/// The "someone else holds the lock" OS answer of a non-blocking lock request.
fn is_would_block(err: &io::Error) -> bool {
    match err.raw_os_error() {
        // macOS and Linux answer `EWOULDBLOCK` (which is `EAGAIN`).
        #[cfg(unix)]
        Some(code) => code == libc::EWOULDBLOCK,
        // Every other OS answer, including Windows' `ERROR_LOCK_VIOLATION` and synthetic errors
        // without an OS code, means a real failure.
        Some(_) => false,
        None => false,
    }
}
