#![allow(clippy::upper_case_acronyms)]

use crate::dto::DtoEntryCodec;
use crate::helpers::{
    atomic_file_switch, deserialize_serde, set_path_access, validate_db_backup_snapshot,
};
use crate::migration::Migration;
use crate::query::rows::RowsOwnedChecked;
use crate::reader::{self, ReadPool};
use crate::store::state_machine::sqlite::TypeConfigSqlite;
use crate::store::state_machine::sqlite::param::Param;
use crate::store::state_machine::sqlite::snapshot_builder::{
    LeasedSnapshot, SQLiteSnapshotBuilder, SnapshotBuildMode, SnapshotSource,
};
use crate::store::state_machine::sqlite::writer::WriterRequest::MetadataRead;
use crate::store::state_machine::sqlite::writer::{
    self, MetaPersistRequest, SqlBatch, SqlTransaction, WriterRequest,
};
use crate::store::{StorageResult, logs};
use crate::{Error, Node, NodeId};
use bincode_next::{Decode, Encode};
use futures_util::{Stream, StreamExt};
use hiqlite_wal::LogStoreReader;
use openraft::storage::{EntryResponder, RaftStateMachine, Snapshot};
use openraft::type_config::alias::{
    EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf,
};
use openraft::{EntryPayload, OptionalSend};
use rusqlite::functions::FunctionFlags;
use rusqlite::{OpenFlags, OptionalExtension, ToSql};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::clone::Clone;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::sync::oneshot;
use tokio::{fs, task, time};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

type Entry = EntryOf<TypeConfigSqlite>;
type SnapshotData = LeasedSnapshot;

pub type Params = Vec<Param>;

/// Total wall-clock budget for retrying the read connections at startup. Each attempt already
/// waits up to 30 s (`busy_timeout`) for exclusive lock holders, so this covers a full contention
/// cycle plus margin; beyond that the failure is unrecoverable and we panic instead of hanging
/// forever.
const READ_CONNS_CONNECT_BUDGET: Duration = Duration::from_secs(60);

/// Non-deterministic SQLite functions that are forbidden on raft write connections,
/// where every node must apply the identical statement. The dashboard pre-scans
/// manual queries against this list to return a proper error instead of the panic.
/// The guard intercepts every form SQLite dispatches through the function table.
pub(crate) const FORBIDDEN_NON_DET_FNS: &[&str] = &[
    "current_date",
    "current_time",
    "current_timestamp",
    "date",
    "datetime",
    "julianday",
    "localtime",
    "localdatetime",
    "now",
    "random",
    "randomblob",
    "strftime",
    "time",
    "timediff",
    "unixepoch",
];

pub struct PathDb(pub String);
pub struct PathBackups(pub String);
pub struct PathSnapshots(pub String);
pub struct PathLockFile(pub String);

// The variant order is part of the raft log format and must stay stable and
// feature-independent (see `CacheRequest` for details).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub enum QueryWrite {
    Execute(Query),
    ExecuteReturning(Query),
    Transaction(Vec<Query>),
    Batch(#[bincode(with_serde)] Cow<'static, str>),
    Migration(Vec<Migration>),
    #[allow(dead_code)] // only constructed with the `backup` feature
    Backup((NodeId, i64)),
    RTT,
}

impl fmt::Display for QueryWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct Query {
    #[bincode(with_serde)]
    pub sql: Cow<'static, str>,
    pub params: Params,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Empty,
    Execute(ResponseExecute),
    ExecuteReturning(ResponseExecuteReturning),
    Transaction(Result<Vec<Result<usize, Error>>, Error>),
    Batch(ResponseBatch),
    Migrate(Result<(), Error>),
    Backup(Result<(), Error>),
    RTT,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResponseExecute {
    pub result: Result<usize, Error>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResponseExecuteReturning {
    pub result: Result<RowsOwnedChecked, Error>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResponseBatch {
    pub result: Result<Vec<Result<usize, Error>>, Error>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSnapshot {
    pub meta: SnapshotMetaOf<TypeConfigSqlite>,
    pub path: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StateMachineData {
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub last_membership: StoredMembershipOf<TypeConfigSqlite>,
    pub last_snapshot_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StateMachineSqlite {
    // pub data: StateMachineData,
    pub(crate) this_node: NodeId,
    path_snapshots: String,
    #[cfg(feature = "backup")]
    path_backups: String,
    path_lock_file: String,

    #[cfg(feature = "s3")]
    pub(crate) s3_config: Option<Arc<crate::s3::S3Config>>,

    /// The handle into the WAL log store that lets snapshot builds fetch a missing log window.
    log_reader: LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>,
    /// Whether snapshot builds rebuild the latest snapshot in place (the default) or build a fresh
    /// copy of it first. Shared with the snapshot builder.
    snapshot_in_place: SnapshotBuildMode,
    /// The in-memory lock that serializes every mutation of the snapshots folder: builds and
    /// installs take it for write, so no two folder mutations interleave. Streaming reads and
    /// startup recovery deliberately stay outside it - see `get_current_snapshot` for why - and
    /// coordinate through the per-file streaming lease instead. Shared with the snapshot builder.
    snapshot_lock: Arc<RwLock<()>>,
    /// Capacity of the prepared statement cache on the writer and the read connections.
    prepared_statement_cache_capacity: usize,

    pub(crate) read_actors: Arc<ReadPool>,
    pub(crate) write_tx: flume::Sender<WriterRequest>,
    #[cfg(feature = "backup")]
    pub(crate) backup_status: Arc<crate::backup::BackupStatus>,
    /// The file name prefix of every backup this node writes: `{prefix}_{node_id}_{ts}.sqlite`.
    #[cfg(feature = "backup")]
    pub(crate) backup_file_prefix: String,
    /// How long local backups stay on disk before the cleanup reaps them.
    #[cfg(feature = "backup")]
    pub(crate) local_backup_keep_for: Duration,
    /// Dedup window for backup triggers, so replayed or concurrent triggers inside 60 seconds
    /// never create multiple backups back-to-back. Shared with the background backup task.
    #[cfg(feature = "backup")]
    pub(crate) backup_dedup: crate::store::state_machine::sqlite::backup::BackupDedup,
}

impl StateMachineSqlite {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new(
        data_dir: &str,
        filename_db: &str,
        this_node: NodeId,
        log_statements: bool,
        prepared_statement_cache_capacity: usize,
        read_pool_size: usize,
        saturated_pool_threshold: Duration,
        slow_query_threshold: Duration,
        log_slow_queries: bool,
        log_reader: LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>,
        snapshot_in_place: SnapshotBuildMode,
        #[cfg(feature = "s3")] s3_config: Option<Arc<crate::s3::S3Config>>,
        do_reset_metadata: bool,
        #[cfg(feature = "backup")] local_backup_keep_for: Duration,
        #[cfg(feature = "backup")] backup_file_prefix: &str,
    ) -> Result<StateMachineSqlite, io::Error> {
        // IMPORTANT: Do NOT change the order of the db exists check!
        // DB recovery will fail otherwise!
        let mut db_exists = Self::db_exists(data_dir, filename_db).await;
        debug!("db_exists in state_machine::new(): {db_exists}");

        let (
            PathDb(path_db),
            PathBackups(path_backups),
            PathSnapshots(path_snapshots),
            PathLockFile(path_lock_file),
        ) = Self::build_folders(data_dir, true).await;

        let lock_file = Self::check_set_lock_file(&path_lock_file, &path_db, &mut db_exists).await;

        // Always start the writer first! -> creates mandatory tables
        let conn = Self::connect(
            path_db.clone(),
            filename_db.to_string(),
            prepared_statement_cache_capacity,
        )
        .await?;
        #[cfg(feature = "backup")]
        let backup_status = Arc::new(crate::backup::BackupStatus::new(&path_backups));
        #[cfg(feature = "s3")]
        backup_status.load_s3_latest().await;
        #[cfg(feature = "s3")]
        if let Some(s3) = &s3_config {
            tokio::spawn(crate::backup::seed_s3_latest(
                s3.clone(),
                backup_status.clone(),
                backup_file_prefix.to_string(),
            ));
        }
        let write_tx = writer::spawn_writer(
            conn,
            prepared_statement_cache_capacity,
            path_lock_file.clone(),
            log_statements,
            do_reset_metadata,
            lock_file,
        );

        let conns = Self::connect_read_conns(
            path_db.as_ref(),
            filename_db,
            prepared_statement_cache_capacity,
            read_pool_size,
        )
        .await?;
        let (read_sender, read_closed) = reader::spawn_read_actors(
            conns,
            saturated_pool_threshold,
            slow_query_threshold,
            log_slow_queries,
        );

        let mut slf = Self {
            // data: state_machine_data,
            this_node,
            path_snapshots,
            #[cfg(feature = "backup")]
            path_backups,
            path_lock_file,
            #[cfg(feature = "s3")]
            s3_config,
            log_reader,
            snapshot_in_place,
            snapshot_lock: Arc::new(RwLock::new(())),
            prepared_statement_cache_capacity,
            read_actors: Arc::new(ReadPool::new(read_sender, read_closed)),
            write_tx,
            #[cfg(feature = "backup")]
            backup_status,
            #[cfg(feature = "backup")]
            backup_file_prefix: backup_file_prefix.to_string(),
            #[cfg(feature = "backup")]
            local_backup_keep_for,
            #[cfg(feature = "backup")]
            backup_dedup: crate::store::state_machine::sqlite::backup::BackupDedup::default(),
        };

        if !db_exists && let Some(snapshot) = slf.read_current_snapshot().await? {
            slf.update_state_machine_(snapshot.path).await?;
        }

        Ok(slf)
    }

    async fn db_exists(data_dir: &str, filename_db: &str) -> bool {
        let path_db = Self::path_db(data_dir);
        let path_db_full = format!("{path_db}/{filename_db}");
        fs::File::open(&path_db_full).await.is_ok()
    }

    pub fn path_base(data_dir: &str) -> String {
        format!("{data_dir}/state_machine")
    }

    pub fn path_backups(data_dir: &str) -> String {
        format!("{}/backups", Self::path_base(data_dir))
    }

    pub fn path_db(data_dir: &str) -> String {
        format!("{}/db", Self::path_base(data_dir))
    }

    pub fn path_snapshots(data_dir: &str) -> String {
        format!("{}/snapshots", Self::path_base(data_dir))
    }

    pub fn path_lock_file(data_dir: &str) -> String {
        format!("{}/lock", Self::path_base(data_dir))
    }

    pub async fn build_folders(
        data_dir: &str,
        create: bool,
    ) -> (PathDb, PathBackups, PathSnapshots, PathLockFile) {
        let path_base = Self::path_base(data_dir);

        let path_db = Self::path_db(data_dir);
        let path_backups = Self::path_backups(data_dir);
        let path_snapshots = Self::path_snapshots(data_dir);
        let path_lock_file = Self::path_lock_file(data_dir);

        if create {
            // this may error if we did already re-create it in a lock file recovery before
            let _ = fs::create_dir_all(&path_db).await;
            set_path_access(&path_base, 0o700)
                .await
                .expect("Cannot set access rights for path_base");
            set_path_access(&path_db, 0o700)
                .await
                .expect("Cannot set access rights for path_db");

            fs::create_dir_all(&path_backups)
                .await
                .expect("create state machine folder backups");
            set_path_access(&path_backups, 0o700)
                .await
                .expect("Cannot set access rights for path_backups");

            fs::create_dir_all(&path_snapshots)
                .await
                .expect("create state machine folder snapshots");
            set_path_access(&path_snapshots, 0o700)
                .await
                .expect("Cannot set access rights for path_snapshots");
        }

        (
            PathDb(path_db),
            PathBackups(path_backups),
            PathSnapshots(path_snapshots),
            PathLockFile(path_lock_file),
        )
    }

    /// Opens the state machine lock file, creating it if needed, and takes its advisory lock
    /// without blocking. While another live process holds the lock, this is an error: that
    /// process owns everything under the `data_dir`.
    pub(crate) fn try_lock_file(path_lock_file: &str) -> Result<std::fs::File, Error> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path_lock_file)
            .map_err(|err| {
                Error::Sqlite(format!("Cannot open lock file {path_lock_file}: {err}").into())
            })?;

        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(Error::Sqlite(
                format!(
                    "State machine lock file {path_lock_file} is held by another live process - \
                     refusing to start on top of it"
                )
                .into(),
            )),
            Err(std::fs::TryLockError::Error(err)) => Err(Error::Sqlite(
                format!("Error locking state machine lock file {path_lock_file}: {err}").into(),
            )),
        }
    }

    /// Checks the state-machine lock file and returns it already holding the advisory
    /// lock, so the caller can hand it to the writer thread (which releases it on shutdown).
    ///
    /// The lock file doubles as a crash marker: we remove it on graceful shutdown, so its mere
    /// presence means the previous run did not shut down cleanly. On top of that we take an
    /// advisory (flock) lock, which the OS releases automatically as soon as the last fd closes
    /// or the process dies. A *held* lock therefore can only come from a live process - unlike
    /// file existence, which also survives a crash. If the file is both present and held, another
    /// process is still using this state machine, so we refuse to start on top of it instead of
    /// silently deleting and rebuilding the DB.
    async fn check_set_lock_file(
        path_lock_file: &str,
        path_db: &str,
        db_exists: &mut bool,
    ) -> std::fs::File {
        // The lock file doubles as a crash marker: we remove it on graceful shutdown, so its mere
        // presence means the previous run did not shut down cleanly. The metadata check and the
        // advisory lock are blocking std file work, so they run inside `spawn_blocking`.
        let path_lock = path_lock_file.to_string();
        let (existed, file) = task::spawn_blocking(move || {
            let existed = std::fs::metadata(&path_lock).is_ok();
            let file = Self::try_lock_file(&path_lock).unwrap_or_else(|err| panic!("{err}"));
            (existed, file)
        })
        .await
        .expect("lock file check task panicked");

        if existed {
            #[cfg(feature = "auto-heal")]
            {
                warn!(
                    "Lock file already exists: {path_lock_file}\n\
                    Node did not shut down gracefully - auto-rebuilding State Machine"
                );

                // if we can't create the lock file, we will delete the current state machine
                // data so it can be rebuilt.
                // TODO is it enough to delete DB only, or do we need to do a full wipe?
                let _ = fs::remove_dir_all(path_db).await;

                // re-create the DB folder
                if let Err(err) = fs::create_dir_all(path_db).await {
                    panic!("Cannot re-create DB folder {path_db}: {err}");
                }

                *db_exists = false;
            }

            #[cfg(not(feature = "auto-heal"))]
            panic!(
                "Lock file already exists: {path_lock_file}\n\
                Node did not shut down gracefully - needs manual interaction"
            );
        }

        file
    }

    /// The read-write opener for a file this codebase creates - the writer's live database.
    ///
    /// It keeps `CREATE`, because the writer is the one that creates the file.  Opens over the
    /// snapshots folder go through `Self::connect_snapshot_file`, which drops `CREATE` so a missing
    /// file fails honestly instead of becoming an empty database.  The read actors' handles come
    /// from [`Self::connect_read_conn`], which opens them read-only.
    ///
    /// `NO_MUTEX` drops the mutex SQLite puts around every call on a connection.  It is a promise
    /// about how the handle is used, not a setting: the caller must keep one thread touching a
    /// connection at a time.  The writer's handle is moved into the writer thread and never leaves
    /// it, and a snapshot metadata read is a handle of its own, used by the one task that opens it.
    ///
    /// `URI` is what `Connection::open` passes, and it stays: a `file:`-style path keeps parsing as
    /// a URI, where dropping the flag would silently turn it into a plain filename.
    pub async fn connect(
        path: String,
        filename_db: String,
        prepared_statement_cache_capacity: usize,
    ) -> Result<rusqlite::Connection, Error> {
        Self::connect_opened(
            format!("{path}/{filename_db}"),
            OpenFlags::SQLITE_OPEN_CREATE,
            prepared_statement_cache_capacity,
        )
        .await
    }

    /// The read-write opener for a file in the snapshots folder that must already exist.
    ///
    /// No `CREATE`: every path reaching here has a file the protocol guarantees - the listed
    /// snapshot of a folder listing, or the named file a build or an install is about to read.  A
    /// missing one has to fail the open honestly: `CREATE` would silently make an empty database
    /// out of it and turn the gap into a misleading "no such table: _metadata" error from the first
    /// metadata query, leaving the empty file behind as debris.
    async fn connect_snapshot_file(
        path_dir: String,
        filename_db: String,
        prepared_statement_cache_capacity: usize,
    ) -> Result<rusqlite::Connection, Error> {
        Self::connect_opened(
            format!("{path_dir}/{filename_db}"),
            OpenFlags::empty(),
            prepared_statement_cache_capacity,
        )
        .await
    }

    async fn connect_opened(
        path_full: String,
        extra_flags: OpenFlags,
        prepared_statement_cache_capacity: usize,
    ) -> Result<rusqlite::Connection, Error> {
        task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open_with_flags(
                &path_full,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | extra_flags
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )?;

            Self::apply_pragmas(&conn, false, prepared_statement_cache_capacity)?;
            Self::overwrite_non_det_fns(&conn);

            Ok(conn)
        })
        .await?
    }

    /// One read connection, opened read-only and warmed up, ready to hand to an actor.
    ///
    /// The warm-up is part of the open, not a step after it: a connection only joins the pool once
    /// it has answered a query, so the first query of a caller does not pay for the first page
    /// reads of a cold file, and a connection that cannot answer one never reaches an actor.
    ///
    /// It reads the schema of the file, which is the first real page read a connection can make:
    /// `SELECT 1` answers from a constant and touches no file at all, so it warms nothing and
    /// proves nothing about the file.  The schema is the right thing to read - it is in every valid
    /// SQLite file, on a fresh one exactly like on an established one, and a file that is not a
    /// database fails on reading it.  `_metadata` would be the obvious table, and it is not usable
    /// here: the writer creates it in its own thread, which this open runs next to, so a fresh
    /// instance would race with the table it warms on.
    ///
    /// `NO_MUTEX` is the same promise as on the writer's handle: this connection is moved into the
    /// actor thread that owns it, and it is the only one that ever touches it.  `URI` is kept for
    /// the same reason it is kept there.
    async fn connect_read_conn(
        path: &str,
        filename_db: &str,
        prepared_statement_cache_capacity: usize,
    ) -> Result<rusqlite::Connection, Error> {
        let path = path.to_string();
        let filename_db = filename_db.to_string();
        task::spawn_blocking(move || {
            let conn = rusqlite::Connection::open_with_flags(
                format!("{path}/{filename_db}"),
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )?;
            Self::apply_pragmas(&conn, true, prepared_statement_cache_capacity)?;
            // The warm-up belongs to the open: a connection only joins the pool once it has
            // answered a query.
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
                row.get::<_, i64>(0)
            })?;
            Ok(conn)
        })
        .await?
    }

    async fn connect_read_conns(
        path: &str,
        filename_db: &str,
        prepared_statement_cache_capacity: usize,
        size: usize,
    ) -> Result<Vec<rusqlite::Connection>, Error> {
        let path_full = format!("{path}/{filename_db}");

        // Bounded retry over the whole set: each attempt already waits up to 30 s (busy_timeout)
        // for exclusive lock holders.  After the total budget the failure is unrecoverable at
        // startup, so we panic instead of retrying forever.
        let deadline = Instant::now() + READ_CONNS_CONNECT_BUDGET;
        let mut last_warn = None;

        let mut conns = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = loop {
                match Self::connect_read_conn(path, filename_db, prepared_statement_cache_capacity)
                    .await
                {
                    Ok(conn) => break conn,
                    Err(err) => {
                        let now = Instant::now();
                        if now >= deadline {
                            panic!(
                                "Read connection to '{path_full}' still failing after \
                                 {READ_CONNS_CONNECT_BUDGET:?} of retries (last error: {err:?}). \
                                 Unrecoverable at startup - panicking instead of retrying forever."
                            );
                        }
                        if last_warn.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5))
                        {
                            warn!(
                                "Read connection to '{path_full}' failing: {err:?}; retrying for \
                                 up to {READ_CONNS_CONNECT_BUDGET:?} in total"
                            );
                            last_warn = Some(now);
                        }
                        time::sleep(Duration::from_millis(10)).await;
                    }
                }
            };
            conns.push(conn);
        }

        Ok(conns)
    }

    /// Applies the pragmas of one connection, in the shape its role is allowed to write.
    ///
    /// The pragmas that change the database file itself - the journal mode, the page size, the
    /// vacuum mode and `PRAGMA optimize` - belong to the writer alone.  It opens first, it owns the
    /// file, and a read handle is opened read-only, so a read connection that tried to set them
    /// would fail with `SQLITE_READONLY` on any file that is not already in that shape, which is
    /// exactly what a database restored from a backup file is.  Everything a read connection does
    /// set is scoped to its own connection.
    pub(crate) fn apply_pragmas(
        conn: &rusqlite::Connection,
        read_only: bool,
        prepared_statement_cache_capacity: usize,
    ) -> Result<(), rusqlite::Error> {
        // The busy timeout goes first on purpose: every pragma below can write, and a write that
        // meets contention must wait out the 30 s instead of failing with `SQLITE_BUSY`, which
        // must never surface on any of our paths. Backups and snapshot restores hold their locks
        // for whole windows, so later pragmas would otherwise run with a zero timeout.
        conn.busy_timeout(Duration::from_secs(30))?;

        if !read_only {
            // These pragmas only set the desired layout. An existing file takes them on with the
            // writer's VACUUM, never from this shared connection helper.
            conn.pragma_update(None, "page_size", 4096)?;
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            // `PRAGMA optimize` writes ANALYZE stats into the database file.
            conn.pragma_update(None, "optimize", "0x10002")?;
        }

        // synchronous set to OFF is not an issue in our case.
        // If the OS crashes before it could flush any buffers to disk, we will rebuild the DB
        // anyway from the logs store just to be 100% sure that all cluster members are in a
        // consistent state. Setting it to OFF here gives us an ~18% boost compared to NORMAL while
        // not having any disadvantage with the Raft setup.
        conn.pragma_update(None, "synchronous", "OFF")?;

        conn.pragma_update(None, "journal_size_limit", 16384)?;
        conn.pragma_update(None, "wal_autocheckpoint", 4_000)?;

        // setting in-memory temp_store actually slows down SELECTs a little bit
        // conn.pragma_update(None, "temp_store", "memory")?;

        conn.pragma_update(None, "foreign_keys", "ON")?;

        // note:
        // in tests, `mmap_size` did not show any performance benefit with the settings above

        // only allow select statements
        if read_only {
            conn.pragma_update(None, "query_only", true)?;
        } else {
            // `locking_mode=EXCLUSIVE` on the writer is off on purpose, and it is not a tuning
            // knob: while any connection holds the database in exclusive locking mode, every
            // query against it answers `SQLITE_BUSY`, so the read actors stop answering.  Its
            // documented gains are a small drop in filesystem syscalls and WAL without the
            // shared-memory wal-index, which is for a process that is the only one touching the
            // file.  This node is the opposite: one writer thread and `read_pool_size` readers,
            // reading while it writes, which is the whole point of WAL here.  Measured: readers
            // on read-only handles fail their first query with "database is locked" the moment
            // the writer sets it.
        }

        conn.set_prepared_statement_cache_capacity(prepared_statement_cache_capacity);

        #[cfg(debug_assertions)]
        if !read_only {
            let journal_mode: String =
                conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
            debug_assert!(
                journal_mode.eq_ignore_ascii_case("wal"),
                "writer journal_mode is {journal_mode:?}, expected WAL"
            );
            let busy_timeout: i64 =
                conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
            debug_assert_eq!(busy_timeout, 30_000, "writer busy_timeout");
            let synchronous: i64 =
                conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
            debug_assert_eq!(synchronous, 0, "writer synchronous");
            let journal_size_limit: i64 =
                conn.pragma_query_value(None, "journal_size_limit", |row| row.get(0))?;
            debug_assert_eq!(journal_size_limit, 16_384, "writer journal_size_limit");
            let wal_autocheckpoint: i64 =
                conn.pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))?;
            debug_assert_eq!(wal_autocheckpoint, 4_000, "writer wal_autocheckpoint");
            let foreign_keys: i64 =
                conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
            debug_assert_eq!(foreign_keys, 1, "writer foreign_keys");
        }

        Ok(())
    }

    pub(crate) fn overwrite_non_det_fns(conn: &rusqlite::Connection) {
        // Overwrite the non-deterministic functions with a panicking guard: using one on
        // the write path would diverge the cluster, so it fails loudly.
        // No query-string scan: the guard only runs when a statement actually calls the
        // function, so queries that never use them pay nothing.
        for &name in FORBIDDEN_NON_DET_FNS {
            conn.create_scalar_function(
                name,
                -1,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                move |_| -> rusqlite::Result<String> {
                    panic!(
                        "forbidden usage of `{name}()` - non-deterministic functions must never be \
                        used for writing connections in a Raft cluster"
                    )
                },
            )
            .expect("Cannot register forbidden function");
        }
    }

    // The error type is huge, but defined by the openraft trait.
    #[allow(clippy::result_large_err)]
    async fn update_state_machine_(&mut self, snapshot_path: String) -> Result<(), io::Error> {
        let (tx, rx) = oneshot::channel();
        self.write_tx
            .send_async(WriterRequest::SnapshotApply((snapshot_path, tx)))
            .await
            .expect("SQLite Writer rx to always be listening");

        rx.await.expect("Snapshot installation to succeed")?;

        Ok(())
    }

    /// Publishes a snapshot a peer streamed into the agreed receive file: validate it, restore the
    /// live database from it, then rename the copy under its own id and reap what it supersedes.
    async fn install_received(&mut self, src: String) -> Result<(), io::Error> {
        // openraft 0.10 gives us no snapshot id to name the file with, so we pick our own.
        let dest_filename = Uuid::now_v7().to_string();
        let dest = format!("{}/{}", self.path_snapshots, dest_filename);

        validate_db_backup_snapshot(src.clone()).await?;

        // Publishing, superseding and sweeping must not overlap a snapshot build or another install:
        // the in-memory folder lock serializes all of them. Hold it across the restore too, so no
        // backup build can sample the old writer state and publish a snapshot while this install
        // replaces the database, then survive cleanup under an active lease.
        let folder_lock = self.snapshot_lock.clone();
        let _folder = folder_lock.write().await;

        // Restore from the received file before publishing it. If the restore fails, no new
        // snapshot exists under a valid ID, so a restart cannot select a snapshot this node's
        // database was never restored from. Publishing first would leave exactly that behind.
        self.update_state_machine_(src.clone()).await?;

        atomic_file_switch(src, &dest).await?;

        // Installing a snapshot supersedes this node's previous one, and the node runs on exactly
        // one snapshot file.
        SQLiteSnapshotBuilder::delete_old_snapshots(&self.path_snapshots, &dest_filename).await;
        SQLiteSnapshotBuilder::sweep(&self.path_snapshots).await;

        Ok(())
    }

    // The error type is huge, but defined by the openraft trait.
    #[allow(clippy::result_large_err)]
    async fn read_current_snapshot(&mut self) -> StorageResult<Option<StoredSnapshot>> {
        let mut list = tokio::fs::read_dir(&self.path_snapshots).await?;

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
            let file_name = entry.file_name();
            let name = file_name.to_str().unwrap_or("UNKNOWN");
            let Ok(id) = Uuid::parse_str(name) else {
                debug!("Non-UUID in snapshots folder");
                continue;
            };

            let meta = entry.metadata().await?;
            if meta.is_dir() {
                warn!("Invalid folder in snapshots dir: {}", name);
                continue;
            }

            if let Some(curr) = &snapshot_id {
                if &id > curr {
                    snapshot_id = Some(id);
                }
            } else {
                snapshot_id = Some(id);
            }
        }

        if snapshot_id.is_none() {
            return Ok(None);
        }

        let id = snapshot_id.unwrap();
        let path_snapshot = format!("{}/{}", self.path_snapshots, id);
        let db_path = self.path_snapshots.clone();
        let filename_db = id.to_string();

        // open a DB connection to read out the metadata - no `CREATE`, the listed file exists
        let conn = Self::connect_snapshot_file(db_path, filename_db, 2).await?;

        // let path_snapshot_clone = path_snapshot.clone();
        let path_dbg = path_snapshot.clone();
        let metadata = task::spawn_blocking(move || {
            let mut stmt = conn
                .prepare("SELECT data FROM _metadata WHERE key = 'meta'")
                .map_err(|err| {
                    Error::Sqlite(
                        format!("Error preparing metadata read stmt in read from snapshot: {err}")
                            .into(),
                    )
                })?;
            let mut metadata = stmt
                .query_row((), |row| {
                    let meta_bytes: Vec<u8> = row.get(0)?;
                    let metadata: StateMachineData =
                        deserialize_serde(&meta_bytes).expect("Metadata to deserialize ok");
                    Ok(metadata)
                })
                .map_err(|err| {
                    Error::Sqlite(
                        format!("Error reading metadata from Snapshot '{path_dbg}': {err}").into(),
                    )
                })?;

            Ok::<StateMachineData, Error>(metadata)
        })
        .await?;

        let metadata = metadata?;

        // openraft 0.10 has no `snapshot_id` in `SnapshotMeta` anymore; the file name is the
        // snapshot's identity on disk. `last_snapshot_id` stays in our metadata, but a snapshot
        // installed from a peer keeps the sender's id there, so it is advisory only.
        let meta = SnapshotMetaOf::<TypeConfigSqlite> {
            last_log_id: metadata.last_applied_log_id,
            last_membership: metadata.last_membership,
        };
        let snapshot = StoredSnapshot {
            meta,
            path: path_snapshot,
        };

        Ok(Some(snapshot))
    }

    /// Reads the `_metadata` row of one snapshot file, the boundary it carries.
    async fn read_snapshot_metadata(&self, name: &str) -> Result<StateMachineData, io::Error> {
        // The name is owned, so the blocking read task can outlive this borrow.
        let name = name.to_string();
        let conn = Self::connect_snapshot_file(self.path_snapshots.clone(), name.clone(), 2)
            .await
            .map_err(|err| {
                io::Error::other(format!("open snapshot {name} for metadata read: {err}"))
            })?;
        task::spawn_blocking(move || {
            let bytes: Vec<u8> = conn
                .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |row| {
                    row.get(0)
                })
                .map_err(|err| {
                    io::Error::other(format!("read _metadata from snapshot {name}: {err}"))
                })?;
            deserialize_serde::<StateMachineData>(&bytes).map_err(|err| {
                io::Error::other(format!("deserialize _metadata from snapshot {name}: {err}"))
            })
        })
        .await
        .map_err(|err| io::Error::other(format!("metadata read task panicked: {err}")))?
    }
}

impl RaftStateMachine<TypeConfigSqlite> for StateMachineSqlite {
    type SnapshotData = LeasedSnapshot;
    type SnapshotBuilder = SQLiteSnapshotBuilder;

    async fn applied_state(
        &mut self,
    ) -> Result<
        (
            Option<LogIdOf<TypeConfigSqlite>>,
            StoredMembershipOf<TypeConfigSqlite>,
        ),
        io::Error,
    > {
        let (ack, rx) = oneshot::channel();
        self.write_tx
            .send_async(WriterRequest::MetadataRead(ack))
            .await
            .map_err(|err| io::Error::other(format!("sql writer channel closed: {err}")))?;
        let data = rx
            .await
            .map_err(|err| io::Error::other(format!("metadata reply dropped: {err}")))?;

        debug!("applied_state: {:?}", data);

        Ok((data.last_applied_log_id, data.last_membership))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: Stream<Item = Result<EntryResponder<TypeConfigSqlite>, io::Error>>
            + Unpin
            + OptionalSend,
    {
        while let Some(item) = entries.next().await {
            let (entry, responder) = item?;

            let last_applied_log_id = Some(entry.log_id);

            // TODO if we always collect 1 in-flight req in a temp var to always have 1 req prepared
            // before we await the rx before, we could probably improve the throughput here a bit
            // in exchange for a more complicated logic -> test!

            let resp = match entry.payload {
                // TODO we probably need to update the log id in writer in case of ::Empty?
                EntryPayload::Blank => Response::Empty,

                EntryPayload::Normal(QueryWrite::Execute(Query { sql, params })) => {
                    let (tx, rx) = oneshot::channel();
                    let query = writer::Query::Execute(writer::SqlExecute {
                        sql,
                        params,
                        last_applied_log_id,
                        tx,
                    });

                    self.write_tx
                        .send_async(WriterRequest::Query(query))
                        .await
                        .expect("sql writer to always be listening");

                    let result = rx.await.expect("to always get a response from sql writer");
                    Response::Execute(ResponseExecute { result })
                }

                EntryPayload::Normal(QueryWrite::ExecuteReturning(Query { sql, params })) => {
                    let (tx, rx) = oneshot::channel();
                    let query = writer::Query::ExecuteReturning(writer::SqlExecuteReturning {
                        sql,
                        params,
                        last_applied_log_id,
                        tx,
                    });

                    self.write_tx
                        .send_async(WriterRequest::Query(query))
                        .await
                        .expect("sql writer to always be listening");

                    let result = rx.await.expect("to always get a response from sql writer");
                    Response::ExecuteReturning(ResponseExecuteReturning { result })
                }

                EntryPayload::Normal(QueryWrite::Transaction(queries)) => {
                    let (tx, rx) = oneshot::channel();
                    let req = WriterRequest::Query(writer::Query::Transaction(SqlTransaction {
                        queries,
                        last_applied_log_id,
                        tx,
                    }));

                    self.write_tx
                        .send_async(req)
                        .await
                        .expect("sql writer to always be listening");

                    let result = rx.await.expect("to always get a response from sql writer");
                    Response::Transaction(result)
                }

                EntryPayload::Normal(QueryWrite::Batch(sql)) => {
                    let (tx, rx) = oneshot::channel();
                    let req = WriterRequest::Query(writer::Query::Batch(SqlBatch {
                        sql,
                        last_applied_log_id,
                        tx,
                    }));

                    self.write_tx
                        .send_async(req)
                        .await
                        .expect("sql writer to always be listening");

                    let result = rx.await.expect("to always get a response from sql writer");
                    Response::Batch(ResponseBatch { result })
                }

                EntryPayload::Normal(QueryWrite::Backup((node_id, ts))) => {
                    #[cfg(feature = "backup")]
                    {
                        let (ack, rx) = oneshot::channel();
                        let req = WriterRequest::Applied(writer::AppliedRequest {
                            last_applied_log_id,
                            ack,
                        });
                        self.write_tx
                            .send_async(req)
                            .await
                            .expect("sql writer to always be listening");
                        rx.await
                            .expect("to always get an applied response from sql writer");
                        let res = self.trigger_backup(node_id, ts).await;
                        Response::Backup(res)
                    }
                    #[cfg(not(feature = "backup"))]
                    unreachable!("Backup requires the `backup` feature")
                }

                EntryPayload::Normal(QueryWrite::Migration(migrations)) => {
                    let (tx, rx) = oneshot::channel();
                    let req = WriterRequest::Migrate(writer::Migrate {
                        migrations,
                        last_applied_log_id,
                        tx,
                    });

                    self.write_tx
                        .send_async(req)
                        .await
                        .expect("sql writer to always be listening");

                    let result = rx.await.expect("to always get a response from sql writer");
                    Response::Migrate(result)
                }

                EntryPayload::Normal(QueryWrite::RTT) => {
                    let (ack, rx) = oneshot::channel();
                    let req = WriterRequest::RTT(writer::RTTRequest {
                        last_applied_log_id,
                        ack,
                    });

                    self.write_tx
                        .send_async(req)
                        .await
                        .expect("sql writer to always be listening");

                    rx.await.expect("to always get a response from sql writer");
                    Response::RTT
                }

                EntryPayload::Membership(mem) => {
                    let (ack, rx) = oneshot::channel();
                    let req = WriterRequest::MetadataMembership(writer::MetaMembershipRequest {
                        last_membership: StoredMembershipOf::<TypeConfigSqlite>::new(
                            Some(entry.log_id),
                            mem,
                        ),
                        last_applied_log_id,
                        ack,
                    });

                    self.write_tx
                        .send_async(req)
                        .await
                        .expect("sql writer to always be listening");

                    rx.await.expect("to always get a response from sql writer");

                    Response::Empty
                }
            };

            if let Some(responder) = responder {
                responder.send(resp);
            }
        }

        // End of a write chunk: all entries in this apply batch are committed. Ask the writer
        // to reclaim free pages if the freelist has grown past the threshold. The send waits
        // for queue space on the bounded channel on purpose: dropping the check when the queue
        // is full would silently skip the reclaim under high traffic, which is exactly when
        // free pages pile up fastest.
        let _ = self.write_tx.send_async(WriterRequest::VacuumCheck).await;

        Ok(())
    }

    #[tracing::instrument(level = "trace", skip(self))]
    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        // TODO clean up possibly existing restore files inside snapshot builder upon success

        SQLiteSnapshotBuilder {
            #[cfg(feature = "backup")]
            path_backups: self.path_backups.clone(),
            path_snapshots: self.path_snapshots.clone(),
            write_tx: self.write_tx.clone(),
            log_reader: self.log_reader.clone(),
            snapshot_in_place: self.snapshot_in_place,
            snapshot_lock: self.snapshot_lock.clone(),
        }
    }

    #[tracing::instrument(level = "trace", skip(self, _meta, snapshot))]
    async fn install_snapshot(
        &mut self,
        _meta: &SnapshotMetaOf<TypeConfigSqlite>,
        snapshot: Self::SnapshotData,
    ) -> Result<(), io::Error> {
        match snapshot.source() {
            SnapshotSource::Received(path) => self.install_received(path.clone()).await,
            SnapshotSource::Published(path) => {
                // openraft's startup restore hands back this node's own published file because the
                // live database sits behind it.  Restoring from it is all that is missing: the file
                // is already published under its own id, so nothing is renamed or reaped, and the
                // shared lease held over it keeps an in-place rebuild and the folder cleanup off the
                // file while the restore reads it - a removal must take the exclusive lease, which a
                // shared holder blocks.  No folder lock is taken because nothing in the folder moves.
                validate_db_backup_snapshot(path.clone()).await?;
                self.update_state_machine_(path.clone()).await?;
                Ok(())
            }
        }
    }

    #[tracing::instrument(level = "trace", skip(self))]
    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<SnapshotOf<TypeConfigSqlite, Self::SnapshotData>>, io::Error> {
        // This read path deliberately stays outside the in-memory folder lock: a snapshot install
        // holds that lock across its publish during a startup self-heal while openraft's recovery asks
        // for the current snapshot, and taking the lock here would contend with it and risk a startup
        // deadlock. The per-file streaming lease below is the read side's coordination instead, taken
        // before the boundary is read so an in-place rebuild cannot mutate the file between reading
        // its boundary and streaming it - the meta and the file that go to a peer can never disagree.
        // The cost of staying outside the folder lock is that a concurrent build or install can
        // mutate the folder between this listing and the open: a listed file gone or replaced in
        // between fails the read honestly at the open - the snapshots-folder opener carries no
        // `CREATE`, so a vanished file surfaces as an open error rather than an empty database -
        // and openraft retries it. A bounded failure with a retry behind it, never silent corruption.
        // This node runs on exactly one snapshot, so the highest id is the only candidate.
        let Some(name) = SQLiteSnapshotBuilder::latest_snapshot(&self.path_snapshots).await else {
            return Ok(None);
        };
        let path = format!("{}/{}", self.path_snapshots, name);
        let lease = SQLiteSnapshotBuilder::publish_lease(&path).await?;
        let metadata = self.read_snapshot_metadata(&name).await?;

        Ok(Some(SQLiteSnapshotBuilder::snapshot_of(lease, metadata)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opening a snapshot-file path with no file behind it must fail the open and leave nothing
    /// behind.  `CREATE` would quietly make an empty database out of a missing snapshot and turn
    /// the gap into a misleading "no such table: _metadata" error from the first metadata query,
    /// so the snapshots-folder opener drops that flag on purpose.
    #[tokio::test]
    async fn a_missing_snapshot_file_fails_the_open_and_is_not_created() {
        let dir = std::env::temp_dir().join(format!("hiqlite_no_create_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let err = StateMachineSqlite::connect_snapshot_file(
            dir.to_str().unwrap().to_string(),
            "missing.db".to_string(),
            2,
        )
        .await
        .unwrap_err();

        assert!(
            !dir.join("missing.db").exists(),
            "the open must not create the missing file: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The read actors' handles are opened read-only, so SQLite itself is what keeps them from
    /// writing - not only the `query_only` pragma.  `PRAGMA optimize` is the one pragma of the
    /// shared set that writes into the database, and a read-only handle refuses it, which is why
    /// `apply_pragmas` skips it for a read connection.
    #[test]
    fn a_read_connection_is_read_only_at_the_file_layer() {
        let dir =
            std::env::temp_dir().join(format!("hiqlite_read_only_conn_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("read_only.db");

        let writer = rusqlite::Connection::open(&db).unwrap();
        StateMachineSqlite::apply_pragmas(&writer, false, 8).unwrap();
        writer.execute("CREATE TABLE t (a INTEGER)", ()).unwrap();
        writer.execute("INSERT INTO t VALUES (1)", ()).unwrap();

        let reader =
            rusqlite::Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        StateMachineSqlite::apply_pragmas(&reader, true, 8).unwrap();

        let n: i64 = reader
            .query_row("SELECT count(a) FROM t", (), |row| row.get(0))
            .unwrap();
        assert_eq!(n, 1, "a read-only handle must read the writer's data");

        let err = reader.execute("INSERT INTO t VALUES (2)", ()).unwrap_err();
        let text = err.to_string().to_lowercase();
        assert!(
            text.contains("readonly") || text.contains("read only"),
            "a read-only handle must refuse a write: {err}"
        );

        assert!(
            reader.pragma_update(None, "optimize", "0x10002").is_err(),
            "PRAGMA optimize writes ANALYZE stats, so a read-only handle must refuse it"
        );

        drop(reader);
        drop(writer);

        // The shape a restore from a backup file leaves behind: a database that is not in WAL.
        // A read connection opens it and reads it without ever trying to change the file - the
        // journal mode is the writer's to set, and a read-only handle refuses it.
        let restored = dir.join("restored.db");
        let writer = rusqlite::Connection::open(&restored).unwrap();
        writer
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        writer.execute("CREATE TABLE t (a INTEGER)", ()).unwrap();
        writer.execute("INSERT INTO t VALUES (7)", ()).unwrap();
        drop(writer);

        let reader =
            rusqlite::Connection::open_with_flags(&restored, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        StateMachineSqlite::apply_pragmas(&reader, true, 8).unwrap();
        let a: i64 = reader
            .query_row("SELECT a FROM t", (), |row| row.get(0))
            .unwrap();
        assert_eq!(
            a, 7,
            "a read connection must read a restored database that is not in WAL"
        );

        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forbidden_functions_panic_on_purpose_and_fail_the_statement() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        StateMachineSqlite::overwrite_non_det_fns(&conn);

        // The registered closures `panic!` on purpose; rusqlite turns that into a
        // statement error at the FFI boundary, so the query fails.
        let err = conn
            .query_row("SELECT now()", (), |row| row.get::<_, String>(0))
            .unwrap_err();
        assert!(err.to_string().contains("unwinding panic"));

        // the connection stays usable afterwards
        let one: i64 = conn.query_row("SELECT 1", (), |row| row.get(0)).unwrap();
        assert_eq!(one, 1);

        // every registered function panics, not just `now()` - "unwinding panic" proves
        // the call reached our closure, not a missing function. The `current_*` keywords take
        // no parentheses - SQLite parses them bare only - every other name is a call.
        for name in FORBIDDEN_NON_DET_FNS {
            let sql = if name.starts_with("current_") {
                format!("SELECT {name}")
            } else {
                format!("SELECT {name}()")
            };
            let err = conn
                .query_row(&sql, (), |row| row.get::<_, String>(0))
                .unwrap_err();
            assert!(
                err.to_string().contains("unwinding panic"),
                "{name} did not panic: {err}"
            );
        }

        // The keyword forms without parentheses dispatch through the same table, and a
        // `DEFAULT CURRENT_TIMESTAMP` column reaches the guard when SQLite evaluates the
        // default at INSERT time.
        let err = conn
            .query_row("SELECT current_timestamp", (), |row| {
                row.get::<_, String>(0)
            })
            .unwrap_err();
        assert!(err.to_string().contains("unwinding panic"));

        conn.execute_batch("CREATE TABLE guarded_defaults (v TEXT DEFAULT CURRENT_TIMESTAMP)")
            .unwrap();
        let err = conn
            .execute("INSERT INTO guarded_defaults DEFAULT VALUES", ())
            .unwrap_err();
        assert!(err.to_string().contains("unwinding panic"));
    }
}

#[cfg(test)]
mod serialized_enum_order {
    use super::*;

    /// The serialized variant index is part of the raft log format: a reorder
    /// would silently corrupt logs written by older builds with a different
    /// feature set. Pin the current order so a reorder fails this test instead.
    #[test]
    fn query_write_variant_order_is_stable() {
        let idx = |req: &QueryWrite| crate::helpers::serialize(req).unwrap()[0];
        let query = || Query {
            sql: Cow::Owned(String::new()),
            params: vec![],
        };

        assert_eq!(idx(&QueryWrite::Execute(query())), 0);
        assert_eq!(idx(&QueryWrite::ExecuteReturning(query())), 1);
        assert_eq!(idx(&QueryWrite::Transaction(vec![])), 2);
        assert_eq!(idx(&QueryWrite::Batch(Cow::Owned(String::new()))), 3);
        assert_eq!(idx(&QueryWrite::Migration(vec![])), 4);
        assert_eq!(idx(&QueryWrite::Backup((0, 0))), 5);
        assert_eq!(idx(&QueryWrite::RTT), 6);
    }
}

/// Real production payload types must encode to *identical* bytes under bincode 2 and
/// bincode-next, and each crate must be able to decode the other's output. This is what
/// lets us swap crates without migrating existing databases on the SQLite/Raft-log path.
#[cfg(test)]
mod bincode_compat_real_types {
    use super::{Query, QueryWrite};
    use crate::migration::Migration;
    use crate::store::state_machine::sqlite::param::Param;
    use std::borrow::Cow;

    /// Asserts the 1:1 + cross-decode contract for `v` under both configs.
    ///
    /// Equivalence is checked by byte-stable re-encoding rather than `PartialEq`: bincode
    /// encoding is injective, so if decoding `bytes` yields `d` and `encode(d) == bytes`,
    /// then `d == v`. That works for these types (which do not derive `PartialEq`) and also
    /// proves the decode->re-encode round trip is stable in both directions.
    fn assert_1to1<T>(v: &T, label: &str)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug,
    {
        // legacy (fixint): the exact config `helpers::serialize` and the Raft log store
        // persist with today.
        let b2 = bincode::serde::encode_to_vec(v, bincode::config::legacy()).unwrap();
        let bn = bincode_next::serde::encode_to_vec(v, bincode_next::config::legacy()).unwrap();
        assert_eq!(b2, bn, "{label}: legacy bytes differ");

        let (d, n) =
            bincode_next::serde::decode_from_slice::<T, _>(&b2, bincode_next::config::legacy())
                .unwrap();
        assert_eq!(
            n,
            b2.len(),
            "{label}: legacy consumed-length mismatch (bincode-next)"
        );
        let re = bincode_next::serde::encode_to_vec(&d, bincode_next::config::legacy()).unwrap();
        assert_eq!(
            re, b2,
            "{label}: bincode-next decode->re-encode not byte-stable (legacy)"
        );

        let (d, n) =
            bincode::serde::decode_from_slice::<T, _>(&bn, bincode::config::legacy()).unwrap();
        assert_eq!(
            n,
            bn.len(),
            "{label}: legacy consumed-length mismatch (bincode2)"
        );
        let re = bincode::serde::encode_to_vec(&d, bincode::config::legacy()).unwrap();
        assert_eq!(
            re, bn,
            "{label}: bincode2 decode->re-encode not byte-stable (legacy)"
        );

        // standard (varint): the default wire config.
        let b2s = bincode::serde::encode_to_vec(v, bincode::config::standard()).unwrap();
        let bns = bincode_next::serde::encode_to_vec(v, bincode_next::config::standard()).unwrap();
        assert_eq!(b2s, bns, "{label}: standard bytes differ");

        let (d, n) =
            bincode_next::serde::decode_from_slice::<T, _>(&b2s, bincode_next::config::standard())
                .unwrap();
        assert_eq!(
            n,
            b2s.len(),
            "{label}: standard consumed-length mismatch (bincode-next)"
        );
        let re = bincode_next::serde::encode_to_vec(&d, bincode_next::config::standard()).unwrap();
        assert_eq!(
            re, b2s,
            "{label}: bincode-next decode->re-encode not byte-stable (standard)"
        );

        let (d, n) =
            bincode::serde::decode_from_slice::<T, _>(&bns, bincode::config::standard()).unwrap();
        assert_eq!(
            n,
            bns.len(),
            "{label}: standard consumed-length mismatch (bincode2)"
        );
        let re = bincode::serde::encode_to_vec(&d, bincode::config::standard()).unwrap();
        assert_eq!(
            re, bns,
            "{label}: bincode2 decode->re-encode not byte-stable (standard)"
        );
    }

    fn sample_query() -> Query {
        Query {
            sql: Cow::Owned("INSERT INTO t (a, b, c) VALUES (?1, ?2, ?3)".to_string()),
            params: vec![
                Param::Null,
                Param::Integer(i64::MAX),
                Param::Real(-1.5f64),
                Param::Text("text param".into()),
                Param::Blob(vec![0u8, 1, 2, 3]),
            ],
        }
    }

    #[test]
    fn query_write_variants_are_byte_identical() {
        let q = sample_query();
        assert_1to1(&QueryWrite::Execute(q.clone()), "Execute");
        assert_1to1(&QueryWrite::ExecuteReturning(q.clone()), "ExecuteReturning");
        assert_1to1(
            &QueryWrite::Transaction(vec![q.clone(), q.clone()]),
            "Transaction",
        );
        assert_1to1(
            &QueryWrite::Batch(Cow::Owned("BEGIN; SELECT 1; COMMIT".to_string())),
            "Batch",
        );
        let migration = Migration {
            id: 1,
            name: "create_t".into(),
            hash: "ab".into(),
            content: b"CREATE TABLE t (a INTEGER)".to_vec(),
        };
        assert_1to1(&QueryWrite::Migration(vec![migration]), "Migration");
        assert_1to1(&QueryWrite::Backup((1u64, 0i64)), "Backup");
        assert_1to1(&QueryWrite::RTT, "RTT");
    }

    #[test]
    fn param_variants_are_byte_identical() {
        let cases: Vec<(&str, Param)> = vec![
            ("Null", Param::Null),
            ("Integer", Param::Integer(i64::MIN)),
            ("Real", Param::Real(f64::MAX)),
            ("Text", Param::Text("text".into())),
            ("Blob", Param::Blob(vec![0u8; 16])),
            (
                "StmtOutputIndexed",
                Param::StmtOutputIndexed(2usize, 3usize),
            ),
            (
                "StmtOutputNamed",
                Param::StmtOutputNamed(1usize, Cow::Owned("col".to_string())),
            ),
        ];
        for (label, p) in cases {
            assert_1to1(&p, label);
        }
    }

    #[test]
    fn query_is_byte_identical() {
        assert_1to1(&sample_query(), "Query");
    }
}

/// Native SIMD path interop with legacy bincode2 serde data.
///
/// This is the load-bearing guarantee for moving the persisted SQLite/Raft-log path to
/// bincode-next's fast SIMD derive: bytes written by *today's* production codec
/// (`bincode = "2"`, serde adapter) must decode correctly with the new SIMD decoder, and
/// (for mixed-version clusters / rollback) bytes written by the new SIMD encoder must
/// still decode with the old bincode2 serde decoder.
///
/// `NParam`/`NQuery`/`NMigration`/`NQueryWrite` are structural mirrors of the real
/// types, using bincode-next's native `Encode`/`Decode` derive (the SIMD path). They must
/// match the real types field-for-field and variant-for-variant.
#[cfg(test)]
mod bincode_compat_native_simd {
    use super::{Query, QueryWrite};
    use crate::migration::Migration;
    use crate::store::state_machine::sqlite::param::Param;
    use std::borrow::Cow;

    use bincode_next::{Decode, Encode};

    #[derive(Encode, Decode, PartialEq, Debug, Clone)]
    enum NParam {
        Null,
        Integer(i64),
        Real(f64),
        Text(String),
        Blob(Vec<u8>),
        StmtOutputIndexed(usize, usize),
        StmtOutputNamed(usize, String),
    }

    #[derive(Encode, Decode, PartialEq, Debug, Clone)]
    struct NQuery {
        sql: String,
        params: Vec<NParam>,
    }

    #[derive(Encode, Decode, PartialEq, Debug, Clone)]
    struct NMigration {
        id: u32,
        name: String,
        hash: String,
        content: Vec<u8>,
    }

    #[derive(Encode, Decode, PartialEq, Debug, Clone)]
    enum NQueryWrite {
        Execute(NQuery),
        ExecuteReturning(NQuery),
        Transaction(Vec<NQuery>),
        Batch(String),
        Migration(Vec<NMigration>),
        Backup((u64, i64)),
        RTT,
    }

    /// Proves bidirectional interop for one logical value under both configs.
    ///
    /// Direction 1 (the migration guarantee): encode `real` with today's production codec
    /// (`bincode::serde`) and decode those exact bytes with the new SIMD path; the result
    /// must equal `native`.
    ///
    /// Direction 2 (rollback / mixed cluster): encode `native` with the new SIMD path and
    /// decode those bytes with the old `bincode::serde`; the decoded value must re-encode to
    /// the same bytes as `real` (bincode is injective, so equal bytes == equal value). This
    /// works without `PartialEq` on the real types.
    fn check_interop<Real, Native>(real: &Real, native: &Native, label: &str)
    where
        Real: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug,
        Native: Encode + Decode<()> + PartialEq + std::fmt::Debug,
    {
        // ---- legacy (fixint): the exact config hiqlite persists today ----
        let b2 = bincode::serde::encode_to_vec(real, bincode::config::legacy()).unwrap();

        // Direction 1: old bincode2 serde bytes -> new SIMD decode.
        let (d1, n1) =
            bincode_next::decode_from_slice::<Native, _>(&b2, bincode_next::config::legacy())
                .unwrap();
        assert_eq!(
            n1,
            b2.len(),
            "{label}: legacy consumed-length mismatch (SIMD)"
        );
        assert_eq!(
            &d1, native,
            "{label}: SIMD decode of old bincode2 bytes != expected (legacy)"
        );

        // Direction 2: new SIMD bytes -> old bincode2 serde decode.
        let bn = bincode_next::encode_to_vec(native, bincode_next::config::legacy()).unwrap();
        let (d2, n2) =
            bincode::serde::decode_from_slice::<Real, _>(&bn, bincode::config::legacy()).unwrap();
        assert_eq!(
            n2,
            bn.len(),
            "{label}: legacy consumed-length mismatch (bincode2 of SIMD bytes)"
        );
        assert_eq!(
            bincode::serde::encode_to_vec(&d2, bincode::config::legacy()).unwrap(),
            bincode::serde::encode_to_vec(real, bincode::config::legacy()).unwrap(),
            "{label}: bincode2 decode of SIMD bytes != expected (legacy)"
        );

        // ---- standard (varint): the default wire config ----
        let b2s = bincode::serde::encode_to_vec(real, bincode::config::standard()).unwrap();
        let (d1s, n1s) =
            bincode_next::decode_from_slice::<Native, _>(&b2s, bincode_next::config::standard())
                .unwrap();
        assert_eq!(
            n1s,
            b2s.len(),
            "{label}: standard consumed-length mismatch (SIMD)"
        );
        assert_eq!(
            &d1s, native,
            "{label}: SIMD decode of old bincode2 bytes != expected (standard)"
        );

        let bns = bincode_next::encode_to_vec(native, bincode_next::config::standard()).unwrap();
        let (d2s, n2s) =
            bincode::serde::decode_from_slice::<Real, _>(&bns, bincode::config::standard())
                .unwrap();
        assert_eq!(
            n2s,
            bns.len(),
            "{label}: standard consumed-length mismatch (bincode2 of SIMD bytes)"
        );
        assert_eq!(
            bincode::serde::encode_to_vec(&d2s, bincode::config::standard()).unwrap(),
            bincode::serde::encode_to_vec(real, bincode::config::standard()).unwrap(),
            "{label}: bincode2 decode of SIMD bytes != expected (standard)"
        );
    }

    fn sample_params_real() -> Vec<Param> {
        vec![
            Param::Null,
            Param::Integer(i64::MAX),
            Param::Real(-1.5f64),
            Param::Text("text param".into()),
            Param::Blob(vec![0u8, 1, 2, 3]),
            Param::StmtOutputIndexed(2usize, 3usize),
            Param::StmtOutputNamed(1usize, Cow::Owned("col".to_string())),
        ]
    }

    fn sample_params_native() -> Vec<NParam> {
        vec![
            NParam::Null,
            NParam::Integer(i64::MAX),
            NParam::Real(-1.5f64),
            NParam::Text("text param".to_string()),
            NParam::Blob(vec![0u8, 1, 2, 3]),
            NParam::StmtOutputIndexed(2usize, 3usize),
            NParam::StmtOutputNamed(1usize, "col".to_string()),
        ]
    }

    fn sample_query_real() -> Query {
        Query {
            sql: Cow::Owned("INSERT INTO t (a, b, c) VALUES (?1, ?2, ?3)".to_string()),
            params: sample_params_real(),
        }
    }

    fn sample_query_native() -> NQuery {
        NQuery {
            sql: "INSERT INTO t (a, b, c) VALUES (?1, ?2, ?3)".to_string(),
            params: sample_params_native(),
        }
    }

    fn sample_migration_real() -> Migration {
        Migration {
            id: 1,
            name: "create_t".into(),
            hash: "ab".into(),
            content: b"CREATE TABLE t (a INTEGER)".to_vec(),
        }
    }

    fn sample_migration_native() -> NMigration {
        NMigration {
            id: 1,
            name: "create_t".to_string(),
            hash: "ab".to_string(),
            content: b"CREATE TABLE t (a INTEGER)".to_vec(),
        }
    }

    #[test]
    fn param_variants_interop() {
        let cases: Vec<(&str, Param, NParam)> = vec![
            ("Null", Param::Null, NParam::Null),
            (
                "Integer",
                Param::Integer(i64::MIN),
                NParam::Integer(i64::MIN),
            ),
            ("Real", Param::Real(f64::MAX), NParam::Real(f64::MAX)),
            (
                "Text",
                Param::Text("text".into()),
                NParam::Text("text".to_string()),
            ),
            (
                "Blob",
                Param::Blob(vec![0u8; 16]),
                NParam::Blob(vec![0u8; 16]),
            ),
            (
                "StmtOutputIndexed",
                Param::StmtOutputIndexed(2usize, 3usize),
                NParam::StmtOutputIndexed(2usize, 3usize),
            ),
            (
                "StmtOutputNamed",
                Param::StmtOutputNamed(1usize, Cow::Owned("col".to_string())),
                NParam::StmtOutputNamed(1usize, "col".to_string()),
            ),
        ];
        for (label, r, n) in cases {
            check_interop(&r, &n, label);
        }
    }

    #[test]
    fn query_interop() {
        check_interop(&sample_query_real(), &sample_query_native(), "Query");
    }

    #[test]
    fn migration_interop() {
        check_interop(
            &sample_migration_real(),
            &sample_migration_native(),
            "Migration",
        );
    }

    #[test]
    fn query_write_variants_interop() {
        let q = sample_query_real();
        let nq = sample_query_native();
        let m = sample_migration_real();
        let nm = sample_migration_native();

        check_interop::<QueryWrite, NQueryWrite>(
            &QueryWrite::Execute(q.clone()),
            &NQueryWrite::Execute(nq.clone()),
            "QW.Execute",
        );
        check_interop::<QueryWrite, NQueryWrite>(
            &QueryWrite::ExecuteReturning(q.clone()),
            &NQueryWrite::ExecuteReturning(nq.clone()),
            "QW.ExecuteReturning",
        );
        check_interop::<QueryWrite, NQueryWrite>(
            &QueryWrite::Transaction(vec![q.clone(), q.clone()]),
            &NQueryWrite::Transaction(vec![nq.clone(), nq.clone()]),
            "QW.Transaction",
        );
        check_interop::<QueryWrite, NQueryWrite>(
            &QueryWrite::Batch(Cow::Owned("BEGIN; SELECT 1; COMMIT".to_string())),
            &NQueryWrite::Batch("BEGIN; SELECT 1; COMMIT".to_string()),
            "QW.Batch",
        );
        check_interop::<QueryWrite, NQueryWrite>(
            &QueryWrite::Migration(vec![m.clone()]),
            &NQueryWrite::Migration(vec![nm.clone()]),
            "QW.Migration",
        );
        check_interop::<QueryWrite, NQueryWrite>(
            &QueryWrite::Backup((1u64, 0i64)),
            &NQueryWrite::Backup((1u64, 0i64)),
            "QW.Backup",
        );
        check_interop::<QueryWrite, NQueryWrite>(&QueryWrite::RTT, &NQueryWrite::RTT, "QW.RTT");
    }
}

/// Golden-reference tests for the *real* openraft wire payload.
///
/// `helpers::serialize` / `helpers::deserialize` are the single choke point for every byte that
/// crosses the raft wire (`network/raft_client.rs` sends `RaftStreamRequest` through them). The
/// envelope type here is exactly what production serializes: [`RaftStreamRequest`] and its
/// openraft message payloads.
///
/// Two independent guarantees are pinned per variant:
///
/// 1. **Golden bytes** — the base64 of the production-encoded wire bytes is a string constant
///    below. Production encodes with the `bincode_next` serde adapter (`legacy()`); the test also
///    re-encodes with the legacy `bincode` crate to pin the exact byte stream. Because bincode is
///    untyped (raw bytes, no schema), any openraft struct-layout change across versions (field
///    order, added/removed field, type change) silently changes this byte stream; comparing against
///    the pinned constant catches it.
/// 2. **Codec 1:1** — the `bincode_next` serde adapter must emit *byte-identical* output to the
///    production codec on this exact wire type (and cross-decode it), proving the drop-in swap is
///    safe for the real payload, not just hand-built mirrors.
///
/// Only the append golden is a storage guarantee and must never move - a diff there means existing
/// data dirs can't be kept and a data migration is needed. The vote and snapshot goldens pin the
/// current shape after the accepted wire break of 0.10 (`VoteRequest` gained
/// `leadership_transfer_from`), which is what stops 0.9 and 0.10 nodes from talking to each other.
/// The append answer is pinned on its error half only. openraft gives that answer as a result with
/// no serialization of its own, so its bytes are ours, and they moved again with 0.10.2, when the
/// answer started carrying the acknowledged log id and the follower's conflict hint.
#[cfg(test)]
mod raft_wire_goldens {
    use super::{Params, Query, QueryWrite, TypeConfigSqlite};
    use crate::Node;
    use crate::dto::{
        DtoAppendEntriesRequest, DtoAppendEntriesResponse, DtoEntry, DtoEntryView, DtoLeaderId,
        DtoLogId, DtoMembership, DtoRaftError, DtoSnapshotMeta, DtoSnapshotResponse,
        DtoStoredMembership, DtoStreamingError, DtoTransferLeaderError, DtoTransferLeaderRequest,
        DtoVote, DtoVoteRequest, DtoVoteResponse,
    };
    use crate::migration::Migration;
    use crate::network::raft_server::{
        RaftStreamRequest, RaftStreamResponsePayload, SnapshotWireRequest,
    };
    use crate::store::state_machine::sqlite::param::Param;
    use std::borrow::Cow;
    use std::collections::BTreeMap;

    use bincode_next::{Decode, Encode};

    use openraft::RPCTypes;
    use openraft::StorageError;
    use openraft::entry::EntryPayload;
    use openraft::errors::ErrorSource;
    use openraft::errors::NetworkError;
    use openraft::errors::Timeout;
    use openraft::errors::{
        ClientWriteError, Fatal, ForwardReason, ForwardToLeader, LinearizableReadError, RaftError,
        ReplicationClosed, StreamingError, Unreachable,
    };
    use openraft::impls::leader_id_adv::LeaderId;
    use openraft::raft::{
        AppendEntriesRequest, AppendError, AppendResult, ConflictHint, SnapshotResponse,
        TransferLeaderError, TransferLeaderRequest, VoteRequest, VoteResponse,
    };
    use openraft::type_config::alias::{EntryOf, EntryPayloadOf, LogIdOf, MembershipOf, VoteOf};
    use openraft::type_config::alias::{SnapshotMetaOf, StoredMembershipOf};

    // Pinned golden references (see module docs). Regenerate with:
    //   cargo test -p hiqlite --offline --lib raft_wire_goldens::dump_wire_goldens -- --nocapture
    const GOLDEN_APPEND_DB: &str = "AAAAAAcAAAAAAAAABQAAAAAAAAABAAAAAAAAAAEBBAAAAAAAAAAAAAAAAAAAAAoAAAAAAAAACQAAAAAAAAAFAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAABQAAAAAAAAABAAAAAAAAAAEAAAAAAAAAAQAAAAAAAAArAAAAAAAAAElOU0VSVCBJTlRPIHQgKGEsIGIsIGMpIFZBTFVFUyAoPzEsID8yLCA/MykHAAAAAAAAAAAAAAABAAAA/////////38CAAAAAAAAAAAA+L8DAAAACgAAAAAAAAB0ZXh0IHBhcmFtBAAAAAQAAAAAAAAAAAECAwUAAAACAAAAAAAAAAMAAAAAAAAABgAAAAEAAAAAAAAAAwAAAAAAAABjb2wFAAAAAAAAAAEAAAAAAAAAAgAAAAAAAAABAAAAAQAAACsAAAAAAAAASU5TRVJUIElOVE8gdCAoYSwgYiwgYykgVkFMVUVTICg/MSwgPzIsID8zKQcAAAAAAAAAAAAAAAEAAAD/////////fwIAAAAAAAAAAAD4vwMAAAAKAAAAAAAAAHRleHQgcGFyYW0EAAAABAAAAAAAAAAAAQIDBQAAAAIAAAAAAAAAAwAAAAAAAAAGAAAAAQAAAAAAAAADAAAAAAAAAGNvbAUAAAAAAAAAAQAAAAAAAAADAAAAAAAAAAEAAAACAAAAAgAAAAAAAAArAAAAAAAAAElOU0VSVCBJTlRPIHQgKGEsIGIsIGMpIFZBTFVFUyAoPzEsID8yLCA/MykHAAAAAAAAAAAAAAABAAAA/////////38CAAAAAAAAAAAA+L8DAAAACgAAAAAAAAB0ZXh0IHBhcmFtBAAAAAQAAAAAAAAAAAECAwUAAAACAAAAAAAAAAMAAAAAAAAABgAAAAEAAAAAAAAAAwAAAAAAAABjb2wrAAAAAAAAAElOU0VSVCBJTlRPIHQgKGEsIGIsIGMpIFZBTFVFUyAoPzEsID8yLCA/MykHAAAAAAAAAAAAAAABAAAA/////////38CAAAAAAAAAAAA+L8DAAAACgAAAAAAAAB0ZXh0IHBhcmFtBAAAAAQAAAAAAAAAAAECAwUAAAACAAAAAAAAAAMAAAAAAAAABgAAAAEAAAAAAAAAAwAAAAAAAABjb2wFAAAAAAAAAAEAAAAAAAAABAAAAAAAAAABAAAAAwAAABcAAAAAAAAAQkVHSU47IFNFTEVDVCAxOyBDT01NSVQFAAAAAAAAAAEAAAAAAAAABQAAAAAAAAABAAAABAAAAAEAAAAAAAAAAQAAAAgAAAAAAAAAY3JlYXRlX3QCAAAAAAAAAGFiGgAAAAAAAABDUkVBVEUgVEFCTEUgdCAoYSBJTlRFR0VSKQUAAAAAAAAAAQAAAAAAAAAGAAAAAAAAAAEAAAAFAAAAAQAAAAAAAAAAAAAAAAAAAAUAAAAAAAAAAQAAAAAAAAAHAAAAAAAAAAEAAAAGAAAABQAAAAAAAAABAAAAAAAAAGMAAAAAAAAAAgAAAAEAAAAAAAAAAgAAAAAAAAABAAAAAAAAAAIAAAAAAAAAAgAAAAAAAAABAAAAAAAAAAEAAAAAAAAADgAAAAAAAAAxMjcuMC4wLjE6MzA4MQ4AAAAAAAAAMTI3LjAuMC4xOjMwODACAAAAAAAAAAIAAAAAAAAADgAAAAAAAAAxMjcuMC4wLjE6NDA4MQ4AAAAAAAAAMTI3LjAuMC4xOjQwODABBQAAAAAAAAABAAAAAAAAAAkAAAAAAAAA";
    const GOLDEN_VOTE_DB: &str =
        "AQAAAAgAAAAAAAAAAwAAAAAAAAACAAAAAAAAAAABAgAAAAAAAAABAAAAAAAAAAUAAAAAAAAAAA==";
    const GOLDEN_SNAPSHOT_DB: &str = "AgAAAAkAAAAAAAAABgAAAAAAAAABAAAAAAAAAAABBgAAAAAAAAABAAAAAAAAACoAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABsAAAAAAAAAc25hcHNob3QtcGF5bG9hZC0wMTIzNDU2Nzg5AQE=";

    /// Minimal RFC 4648 standard-alphabet base64 encoder (with padding). No external dep.
    fn b64_encode(data: &[u8]) -> String {
        const ALPHA: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            out.push(ALPHA[(b0 >> 2) as usize] as char);
            out.push(ALPHA[((b0 & 0b11) << 4 | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(ALPHA[(((b1 & 0b1111) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(ALPHA[(b2 & 0b11_1111) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn b64_encoder_matches_rfc4648_vectors() {
        assert_eq!(b64_encode(b""), "");
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(b64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(b64_encode(b"foobar"), "Zm9vYmFy");
    }

    // ---- deterministic sample data (fixed values only; no randomness, no maps-of-maps) ----

    fn sample_params() -> Vec<Param> {
        vec![
            Param::Null,
            Param::Integer(i64::MAX),
            Param::Real(-1.5f64),
            Param::Text("text param".into()),
            Param::Blob(vec![0u8, 1, 2, 3]),
            Param::StmtOutputIndexed(2usize, 3usize),
            Param::StmtOutputNamed(1usize, Cow::Owned("col".to_string())),
        ]
    }

    fn sample_query() -> Query {
        Query {
            sql: Cow::Owned("INSERT INTO t (a, b, c) VALUES (?1, ?2, ?3)".to_string()),
            params: sample_params(),
        }
    }

    fn sample_migration() -> Migration {
        Migration {
            id: 1,
            name: "create_t".into(),
            hash: "ab".into(),
            content: b"CREATE TABLE t (a INTEGER)".to_vec(),
        }
    }

    /// The exact wire envelope for `AppendDB`, with entries carrying *every* [`QueryWrite`] variant
    /// plus the Blank and Membership [`EntryPayload`] variants, so one golden pins the whole tree.
    /// The append request of a peer, as openraft builds it and as it travels on the socket.
    fn build_append_db() -> (
        AppendEntriesRequest<TypeConfigSqlite>,
        DtoAppendEntriesRequest<QueryWrite, DtoMembership>,
    ) {
        // Every payload a write can carry, so the golden covers each variant of the app data.
        let q = sample_query();
        let m = sample_migration();
        let data_variants = vec![
            QueryWrite::Execute(q.clone()),
            QueryWrite::ExecuteReturning(q.clone()),
            QueryWrite::Transaction(vec![q.clone(), q.clone()]),
            QueryWrite::Batch(Cow::Owned("BEGIN; SELECT 1; COMMIT".to_string())),
            QueryWrite::Migration(vec![m.clone()]),
            QueryWrite::Backup((1u64, 0i64)),
            QueryWrite::RTT,
        ];

        let mut entries: Vec<EntryOf<TypeConfigSqlite>> = vec![];
        entries.push(EntryOf::<TypeConfigSqlite> {
            log_id: LogIdOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 5u64,
                    node_id: 1u64,
                },
                index: 0u64,
            },
            payload: EntryPayloadOf::<TypeConfigSqlite>::Blank,
        });
        for (i, qw) in data_variants.into_iter().enumerate() {
            entries.push(EntryOf::<TypeConfigSqlite> {
                log_id: LogIdOf::<TypeConfigSqlite> {
                    leader_id: LeaderId {
                        term: 5u64,
                        node_id: 1u64,
                    },
                    index: i as u64 + 1,
                },
                payload: EntryPayloadOf::<TypeConfigSqlite>::Normal(qw),
            });
        }
        // A membership entry exercises the node list and the joint configs of a real membership.
        let mut nodes = BTreeMap::new();
        nodes.insert(
            1u64,
            Node {
                id: 1,
                addr_raft: "127.0.0.1:3081".into(),
                addr_api: "127.0.0.1:3080".into(),
            },
        );
        nodes.insert(
            2u64,
            Node {
                id: 2,
                addr_raft: "127.0.0.1:4081".into(),
                addr_api: "127.0.0.1:4080".into(),
            },
        );
        let membership = MembershipOf::<TypeConfigSqlite>::new(
            vec![std::collections::BTreeSet::from_iter([1u64, 2u64])],
            nodes,
        )
        .unwrap();
        entries.push(EntryOf::<TypeConfigSqlite> {
            log_id: LogIdOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 5u64,
                    node_id: 1u64,
                },
                index: 99u64,
            },
            payload: EntryPayloadOf::<TypeConfigSqlite>::Membership(membership),
        });

        let raft = AppendEntriesRequest::<TypeConfigSqlite> {
            vote: VoteOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 5u64,
                    node_id: 1u64,
                },
                committed: true,
            },
            prev_log_id: Some(LogIdOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 4u64,
                    node_id: 0u64,
                },
                index: 10u64,
            }),
            entries,
            leader_commit: Some(LogIdOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 5u64,
                    node_id: 1u64,
                },
                index: 9u64,
            }),
        };
        let socket = DtoAppendEntriesRequest::from(raft.clone());
        (raft, socket)
    }

    /// The vote request of a peer, in both shapes.
    fn build_vote_db() -> (VoteRequest<TypeConfigSqlite>, DtoVoteRequest) {
        let raft = VoteRequest::<TypeConfigSqlite> {
            vote: VoteOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 3u64,
                    node_id: 2u64,
                },
                committed: false,
            },
            last_log_id: Some(LogIdOf::<TypeConfigSqlite> {
                leader_id: LeaderId {
                    term: 2u64,
                    node_id: 1u64,
                },
                index: 5u64,
            }),
            leadership_transfer_from: None,
        };
        let socket = DtoVoteRequest::from(raft.clone());
        (raft, socket)
    }

    /// A snapshot chunk, which is a type of ours on both sides of the socket.
    fn build_snapshot_db() -> SnapshotWireRequest {
        SnapshotWireRequest {
            request_id: 9usize,
            vote: DtoVote {
                leader_id: DtoLeaderId {
                    term: 6,
                    node_id: 1,
                },
                committed: false,
            },
            meta: DtoSnapshotMeta {
                last_log_id: Some(DtoLogId {
                    leader_id: DtoLeaderId {
                        term: 6,
                        node_id: 1,
                    },
                    index: 42,
                }),
                last_membership: DtoStoredMembership {
                    log_id: None,
                    membership: DtoMembership {
                        configs: vec![std::collections::BTreeSet::new()],
                        nodes: BTreeMap::new(),
                    },
                },
            },
            data: b"snapshot-payload-0123456789".to_vec(),
            first: true,
            last: true,
        }
    }

    /// A request exactly as it travels on the socket: the id of the request and its payload.
    fn wire_append(
        request: DtoAppendEntriesRequest<QueryWrite, DtoMembership>,
    ) -> RaftStreamRequest {
        RaftStreamRequest::AppendDB((7usize, request))
    }

    /// A vote request exactly as it travels on the socket.
    fn wire_vote(request: DtoVoteRequest) -> RaftStreamRequest {
        RaftStreamRequest::VoteDB((8usize, request))
    }

    /// The socket bytes of one request, and the checks that make them trustworthy.
    fn assert_wire<T>(socket: &T, golden: &str, label: &str)
    where
        T: Encode + Decode<()> + PartialEq + std::fmt::Debug,
    {
        // 1. Golden pin: catches any layout change in our own wire types and in the mirrors.
        let bytes = bincode_next::encode_to_vec(socket, bincode_next::config::legacy()).unwrap();
        assert_eq!(
            b64_encode(&bytes),
            golden,
            "{label}: socket bytes differ from the pinned golden"
        );

        // 2. Round trip through the derived codec, with the consumed length checked so a trailing
        //    byte can never hide.
        let (decoded, n) =
            bincode_next::decode_from_slice::<T, _>(&bytes, bincode_next::config::legacy())
                .unwrap();
        assert_eq!(n, bytes.len(), "{label}: consumed length mismatch");
        assert_eq!(&decoded, socket, "{label}: round trip changed the value");
        assert_eq!(
            bincode_next::encode_to_vec(&decoded, bincode_next::config::legacy()).unwrap(),
            bytes,
            "{label}: re-encode differs"
        );
    }

    #[test]
    fn golden_append_db() {
        let (raft, socket) = build_append_db();
        let request = wire_append(socket.clone());
        assert_wire(&request, GOLDEN_APPEND_DB, "AppendDB");
        // The mirror is lossless both ways: openraft's request goes to the socket shape and the
        // socket shape comes back to openraft's, and the second trip over the mirror changes
        // nothing. openraft's request has no equality of its own, so the check runs on the socket
        // side, which is the side that crosses the wire.
        assert_eq!(
            DtoAppendEntriesRequest::from(
                AppendEntriesRequest::<TypeConfigSqlite>::try_from(socket.clone())
                    .expect("a mirrored request converts back")
            ),
            socket,
            "AppendDB: the socket mirror is not stable across a round trip"
        );
        assert_eq!(
            DtoAppendEntriesRequest::from(raft),
            socket,
            "AppendDB: the mirror of openraft's request differs"
        );
    }

    #[test]
    fn golden_vote_db() {
        let (raft, socket) = build_vote_db();
        let request = wire_vote(socket.clone());
        assert_wire(&request, GOLDEN_VOTE_DB, "VoteDB");
        assert_eq!(
            DtoVoteRequest::from(VoteRequest::<TypeConfigSqlite>::from(socket.clone())),
            socket,
            "VoteDB: the socket mirror is not stable across a round trip"
        );
        assert_eq!(
            DtoVoteRequest::from(raft),
            socket,
            "VoteDB: the mirror of openraft's request differs"
        );
    }

    #[test]
    fn golden_snapshot_db() {
        let request = RaftStreamRequest::SnapshotDB(build_snapshot_db());
        assert_wire(&request, GOLDEN_SNAPSHOT_DB, "SnapshotDB");
    }

    /// The socket shape is openraft's own shape, so the bytes a node puts on the wire are the
    /// bytes a node built without this change puts on the wire. This is the check that keeps the
    /// move to the derived encoder from being a wire break for the messages it covers.
    #[test]
    fn dto_bytes_match_the_openraft_layout() {
        // Requests: the same message as openraft's types through the codec of before, and as our
        // socket types through the derived encoder.
        let (append_entries, append) = build_append_db();
        // The log entries a WAL file stores: openraft's entry through the codec of before, our DTO
        // through the derived encoder. The WAL writes one of these per log index.
        for entry in &append_entries.entries {
            assert_eq!(
                codec_of_before(entry),
                dto_bytes(&DtoEntry::from(entry.clone())),
                "WAL entry: the DTO layout differs from the openraft layout"
            );
            // The WAL codec writes through the borrowed view, so its bytes are pinned to the very
            // same layout, a membership payload included.
            assert_eq!(
                codec_of_before(entry),
                dto_bytes(&DtoEntryView::from(entry)),
                "WAL entry: the borrowed view differs from the openraft layout"
            );
        }
        let (vote_request, vote) = build_vote_db();
        let handover = TransferLeaderRequest::<TypeConfigSqlite>::new(
            vote_fixture(),
            3u64,
            Some(log_id_fixture()),
        );
        let requests: Vec<(&str, OldRequest, RaftStreamRequest)> = vec![
            (
                "AppendDB",
                OldRequest::Append((7usize, append_entries)),
                wire_append(append),
            ),
            (
                "VoteDB",
                OldRequest::Vote((8usize, vote_request)),
                wire_vote(vote),
            ),
            (
                "TransferLeaderDB",
                OldRequest::TransferLeader((9usize, handover.clone())),
                RaftStreamRequest::TransferLeaderDB((
                    9usize,
                    DtoTransferLeaderRequest::from(handover),
                )),
            ),
        ];
        for (label, raft, socket) in requests {
            assert_eq!(
                codec_of_before(&raft),
                dto_bytes(&socket),
                "{label}: the DTO layout differs from the openraft layout"
            );
        }

        // The membership a `/cluster/membership` answer carries. That answer goes out on the serde
        // adapter today, for the JSON a client can ask for, and the DTO of the same value has the
        // same bytes, which is what keeps a move of it a codec change and not a wire change.
        let membership = membership_fixture();
        assert_eq!(
            codec_of_before(&membership),
            dto_bytes(&DtoMembership::from(membership.clone())),
            "Membership: the DTO layout differs from the openraft layout"
        );

        // Answers: every shape one can take, including each half of the `Result`.
        let log_id = LogIdOf::<TypeConfigSqlite> {
            leader_id: LeaderId {
                term: 4u64,
                node_id: 1u64,
            },
            index: 10u64,
        };
        let vote = VoteOf::<TypeConfigSqlite> {
            leader_id: LeaderId {
                term: 5u64,
                node_id: 1u64,
            },
            committed: true,
        };
        let stopped = RaftError::<TypeConfigSqlite>::Fatal(Fatal::Stopped);
        let cases: Vec<(&str, OldAnswer, RaftStreamResponsePayload)> = vec![
            // The append answer is compared on its error half: the accepted half has no openraft
            // type to encode, and `Result`'s error slot is the same bytes whatever the ok slot
            // would hold.
            (
                "AppendDB fatal",
                OldAnswer::AppendDB(Err(stopped.clone())),
                RaftStreamResponsePayload::AppendDB(Err(DtoRaftError(stopped.clone()))),
            ),
            (
                "AppendDB storage",
                OldAnswer::AppendDB(Err(RaftError::<TypeConfigSqlite>::Fatal(
                    Fatal::StorageError(storage_error("disk full")),
                ))),
                RaftStreamResponsePayload::AppendDB(Err(DtoRaftError(RaftError::Fatal(
                    Fatal::StorageError(storage_error("disk full")),
                )))),
            ),
            (
                "VoteDB granted",
                OldAnswer::VoteDB(Ok(VoteResponse::new(vote, Some(log_id), true))),
                RaftStreamResponsePayload::VoteDB(Ok(DtoVoteResponse::from(VoteResponse::<
                    TypeConfigSqlite,
                >::new(
                    vote,
                    Some(log_id),
                    true,
                )))),
            ),
            (
                "VoteDB refused",
                OldAnswer::VoteDB(Ok(VoteResponse::new(vote, None, false))),
                RaftStreamResponsePayload::VoteDB(Ok(DtoVoteResponse::from(VoteResponse::<
                    TypeConfigSqlite,
                >::new(
                    vote, None, false
                )))),
            ),
            (
                "VoteDB panicked",
                OldAnswer::VoteDB(Err(RaftError::<TypeConfigSqlite>::Fatal(Fatal::Panicked))),
                RaftStreamResponsePayload::VoteDB(Err(DtoRaftError(RaftError::Fatal(
                    Fatal::Panicked,
                )))),
            ),
            (
                "SnapshotDB ack",
                OldAnswer::SnapshotDB(Ok(SnapshotResponse::new(vote))),
                RaftStreamResponsePayload::SnapshotDB(Ok(DtoSnapshotResponse::from(
                    SnapshotResponse::<TypeConfigSqlite>::new(vote),
                ))),
            ),
            (
                "SnapshotDB unreachable",
                OldAnswer::SnapshotDB(Err(StreamingError::Unreachable(Unreachable::from_string(
                    "peer is down",
                )))),
                RaftStreamResponsePayload::SnapshotDB(Err(DtoStreamingError(
                    StreamingError::Unreachable(Unreachable::from_string("peer is down")),
                ))),
            ),
            (
                "SnapshotDB closed",
                OldAnswer::SnapshotDB(Err(StreamingError::Closed(ReplicationClosed::new(
                    "cancelled",
                )))),
                RaftStreamResponsePayload::SnapshotDB(Err(DtoStreamingError(
                    StreamingError::Closed(ReplicationClosed::new("cancelled")),
                ))),
            ),
            (
                "TransferLeaderDB accepted",
                OldAnswer::TransferLeaderDB(Ok(Ok(()))),
                RaftStreamResponsePayload::TransferLeaderDB(Ok(Ok(()))),
            ),
            (
                "TransferLeaderDB refused",
                OldAnswer::TransferLeaderDB(Ok(Err(
                    TransferLeaderError::<TypeConfigSqlite>::VoteChanged {
                        expected: vote,
                        actual: vote,
                    },
                ))),
                RaftStreamResponsePayload::TransferLeaderDB(Ok(Err(DtoTransferLeaderError(
                    TransferLeaderError::<TypeConfigSqlite>::VoteChanged {
                        expected: vote,
                        actual: vote,
                    },
                )))),
            ),
            (
                "TransferLeaderDB fatal",
                OldAnswer::TransferLeaderDB(Err(stopped.clone())),
                RaftStreamResponsePayload::TransferLeaderDB(Err(DtoRaftError(stopped))),
            ),
        ];
        for (label, raft, socket) in cases {
            assert_eq!(
                codec_of_before(&raft),
                dto_bytes(&socket),
                "{label}: the DTO layout differs from the openraft layout"
            );
        }
    }

    /// The requests as openraft's own types, in the shape the message had on the socket: openraft's
    /// types are what a node without this change puts on the wire.
    /// The request enum of before, with the variant slots in the order the production enum has
    /// them. The snapshot slot is a placeholder: that is the one shape whose bytes changed on
    /// purpose, and `golden_snapshot_db` pins it.
    #[derive(serde::Serialize)]
    enum OldRequest {
        Append((usize, AppendEntriesRequest<TypeConfigSqlite>)),
        Vote((usize, VoteRequest<TypeConfigSqlite>)),
        Snapshot(()),
        TransferLeader((usize, TransferLeaderRequest<TypeConfigSqlite>)),
    }

    /// The answers as openraft's own types, in the shape the message had on the socket. The append
    /// answer's ok half is `()` because openraft has no serializable type for it; only the error
    /// half of that answer is compared.
    #[derive(serde::Serialize)]
    enum OldAnswer {
        AppendDB(Result<(), RaftError<TypeConfigSqlite>>),
        VoteDB(Result<VoteResponse<TypeConfigSqlite>, RaftError<TypeConfigSqlite>>),
        SnapshotDB(Result<SnapshotResponse<TypeConfigSqlite>, StreamingError<TypeConfigSqlite>>),
        TransferLeaderDB(
            Result<Result<(), TransferLeaderError<TypeConfigSqlite>>, RaftError<TypeConfigSqlite>>,
        ),
    }

    /// Every answer an `AppendEntries` can come back with: the two acknowledgements, a conflict with
    /// and without the follower's hint, and a higher vote.
    fn append_answer_fixtures(
        log_id: LogIdOf<TypeConfigSqlite>,
        vote: VoteOf<TypeConfigSqlite>,
    ) -> Vec<AppendResult<TypeConfigSqlite>> {
        let mut later = log_id;
        later.index += 1;
        let hint = ConflictHint::new(vec![log_id, later]);

        vec![
            Ok(Some(log_id)),
            Ok(None),
            Err(AppendError::Conflict { log_id, hint: None }),
            Err(AppendError::Conflict {
                log_id,
                hint: Some(hint),
            }),
            Err(AppendError::HigherVote(vote)),
        ]
    }

    /// A membership with a joint config and two nodes, the shape a `/cluster/membership` answer
    /// carries.
    fn membership_fixture() -> MembershipOf<TypeConfigSqlite> {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            1u64,
            Node {
                id: 1,
                addr_raft: "127.0.0.1:3081".into(),
                addr_api: "127.0.0.1:3080".into(),
            },
        );
        nodes.insert(
            2u64,
            Node {
                id: 2,
                addr_raft: "127.0.0.1:4081".into(),
                addr_api: "127.0.0.1:4080".into(),
            },
        );
        MembershipOf::<TypeConfigSqlite>::new(
            vec![std::collections::BTreeSet::from_iter([1u64, 2u64])],
            nodes,
        )
        .expect("a membership that names every node")
    }

    /// A storage error with a source a test can build.
    fn storage_error(msg: &str) -> StorageError<TypeConfigSqlite> {
        StorageError::write(
            <TypeConfigSqlite as openraft::RaftTypeConfig>::ErrorSource::from_string(msg),
        )
    }

    /// The bytes the codec of before wrote for a message: openraft's own types through the serde
    /// adapter, shaped the way the production message was shaped.
    /// A log id a fixture can hand around.
    fn log_id_fixture() -> LogIdOf<TypeConfigSqlite> {
        LogIdOf::<TypeConfigSqlite> {
            leader_id: LeaderId {
                term: 4u64,
                node_id: 1u64,
            },
            index: 10u64,
        }
    }

    /// A committed vote a fixture can hand around.
    fn vote_fixture() -> VoteOf<TypeConfigSqlite> {
        VoteOf::<TypeConfigSqlite> {
            leader_id: LeaderId {
                term: 5u64,
                node_id: 1u64,
            },
            committed: true,
        }
    }

    /// Encode with the disk codec, decode with the native one, and the other way round, on the real
    /// types and not on a mirror of them.
    ///
    /// The WAL logs and the `_metadata` row are written with the serde adapter of bincode 2, the
    /// crate the format was built with. A type those files carry is only safe to keep if the derived
    /// decoder reads those exact bytes into the same value, and if what the derived encoder writes
    /// is the same format the serde adapter writes.
    fn assert_disk_bytes_decode_natively<T>(value: &T)
    where
        T: serde::Serialize
            + serde::de::DeserializeOwned
            + Encode
            + Decode<()>
            + PartialEq
            + std::fmt::Debug,
    {
        let disk = bincode::serde::encode_to_vec(value, bincode::config::legacy())
            .expect("the disk encode");
        let native: T =
            crate::helpers::deserialize(&disk).expect("the native decode of disk bytes");
        assert_eq!(
            native, *value,
            "the native decoder read other values from the disk format"
        );

        let native_bytes = crate::helpers::serialize(value).expect("the native encode");
        assert_eq!(
            native_bytes, disk,
            "the native encode is not the disk format"
        );

        let back: T = crate::helpers::deserialize_serde(&native_bytes)
            .expect("the serde decode of native bytes");
        assert_eq!(
            back, *value,
            "the serde decoder read the native bytes wrongly"
        );
    }

    #[test]
    fn disk_bytes_decode_into_the_native_types() {
        // Every shape a log entry of the database group can be, with the queries, params and
        // migrations inside it.
        let (append_entries, _) = build_append_db();
        let mut cases = Vec::new();
        for entry in append_entries.entries {
            if let EntryPayload::Normal(write) = entry.payload {
                cases.push(write);
            }
        }
        cases.extend([
            QueryWrite::Batch("select 1".into()),
            QueryWrite::Migration(vec![Migration {
                id: 1,
                name: "init".into(),
                hash: "abcd".into(),
                content: "create table t (a)".into(),
            }]),
            QueryWrite::Transaction(vec![Query {
                sql: "update t set a = ?".into(),
                params: vec![
                    Param::Null,
                    Param::Integer(-7),
                    Param::Real(1.5),
                    Param::Text("text".into()),
                    Param::Blob(vec![1, 2, 3]),
                    Param::StmtOutputIndexed(0, 1),
                    Param::StmtOutputNamed(0, "a".into()),
                ],
            }]),
            QueryWrite::Backup((1, -2)),
            QueryWrite::RTT,
        ]);
        for case in &cases {
            assert_disk_bytes_decode_natively(case);
        }

        // The cache group carries its own log payload, with the bridges of `Cow` leaves. Its
        // module only exists with the `cache` feature, so the whole block is gated with it and the
        // sqlite-only build compiles its tests too.
        #[cfg(feature = "cache")]
        {
            use crate::store::state_machine::memory::state_machine::CacheRequest;
            let cases = vec![
                CacheRequest::Get {
                    cache: "cache".into(),
                    key: "key".into(),
                },
                CacheRequest::Put {
                    cache: "cache".into(),
                    key: "key".into(),
                    value: vec![4, 5, 6],
                    expires: Some(99),
                },
                CacheRequest::GetRemove {
                    cache: "cache".into(),
                    key: "key".into(),
                },
                CacheRequest::Delete {
                    cache: "cache".into(),
                    key: "key".into(),
                },
                CacheRequest::Clear {
                    cache: "cache".into(),
                },
                CacheRequest::ClearAll,
                CacheRequest::Notify((7, vec![8, 9])),
                CacheRequest::Lock(("cache".into(), Some(3))),
                CacheRequest::LockAlive(("cache".into(), 3)),
            ];
            for case in &cases {
                assert_disk_bytes_decode_natively(case);
            }
        }
    }

    /// Encode, decode and encode again on the serde adapter, which is the format openraft's own
    /// types travel in: the metrics answer, the error half of an answer and the persisted files.
    ///
    /// This is the proof that the serde feature we keep is a round trip and not a one-way print.
    /// A value that comes back changed, or that encodes to other bytes the second time, means the
    /// format we persist and the format a peer answers in are not stable.
    fn assert_serde_round_trip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let config = bincode_next::config::legacy();
        let bytes = bincode_next::serde::encode_to_vec(value, config).expect("a serde encode");
        let read: T = bincode_next::serde::decode_from_slice(bytes.as_slice(), config)
            .expect("a serde decode")
            .0;
        assert_eq!(read, *value, "the serde round trip changed the value");
        assert_eq!(
            bincode_next::serde::encode_to_vec(&read, config).expect("a serde re-encode"),
            bytes,
            "the serde re-encode differs from the first encode"
        );
    }

    /// Encode, decode and encode again on the derived codecs, the format the sockets carry.
    fn assert_dto_round_trip<T>(value: &T)
    where
        T: Encode + Decode<()> + PartialEq + std::fmt::Debug,
    {
        let config = bincode_next::config::legacy();
        let bytes = bincode_next::encode_to_vec(value, config).expect("a DTO encode");
        let (read, consumed) = bincode_next::decode_from_slice::<T, _>(bytes.as_slice(), config)
            .expect("a DTO decode");
        assert_eq!(consumed, bytes.len(), "the DTO decode left bytes unread");
        assert_eq!(read, *value, "the DTO round trip changed the value");
        assert_eq!(
            bincode_next::encode_to_vec(&read, config).expect("a DTO re-encode"),
            bytes,
            "the DTO re-encode differs from the first encode"
        );
    }

    #[test]
    fn openraft_types_round_trip_on_their_serde_format() {
        let log_id = log_id_fixture();
        assert_serde_round_trip(&log_id);

        let vote = vote_fixture();
        assert_serde_round_trip(&vote);

        let membership = membership_fixture();
        assert_serde_round_trip(&membership);

        let stored = StoredMembershipOf::<TypeConfigSqlite>::new(Some(log_id), membership.clone());
        assert_serde_round_trip(&stored);

        let meta = SnapshotMetaOf::<TypeConfigSqlite> {
            last_log_id: Some(log_id),
            last_membership: stored,
        };
        assert_serde_round_trip(&meta);

        // The request that replicates a write has no `PartialEq` in openraft, so its shape is
        // pinned by the byte comparison above and by the DTO round trip, not here.
        let (vote_request, _) = build_vote_db();
        assert_serde_round_trip(&vote_request);

        let response = VoteResponse::<TypeConfigSqlite>::new(vote, Some(log_id), true);
        assert_serde_round_trip(&response);

        let response = SnapshotResponse::<TypeConfigSqlite>::new(vote);
        assert_serde_round_trip(&response);

        let handover = TransferLeaderRequest::<TypeConfigSqlite>::new(vote, 3u64, Some(log_id));
        assert_serde_round_trip(&handover);

        // The socket answers carry `RaftError` with an uninhabitable API half, so the only value
        // in it is a fatal. The API answers of a client box the rich API errors next to it.
        for fatal in [
            Fatal::Stopped,
            Fatal::Panicked,
            Fatal::StorageError(storage_error("disk full")),
        ] {
            assert_serde_round_trip(&fatal);
            assert_serde_round_trip(&RaftError::<TypeConfigSqlite>::Fatal(fatal));
        }

        assert_serde_round_trip(&storage_error("write failed"));
        assert_serde_round_trip(&Unreachable::<TypeConfigSqlite>::from_string("peer gone"));
        assert_serde_round_trip(&timeout_fixture());
        assert_serde_round_trip(&NetworkError::<TypeConfigSqlite>::from_string("reset"));
        assert_serde_round_trip(&ReplicationClosed::new("leader stepped down"));

        let forward = forward_fixture();
        assert_serde_round_trip(&forward);
        assert_serde_round_trip(&ClientWriteError::ForwardToLeader(forward.clone()));
        assert_serde_round_trip(&ClientWriteError::LogEntryDiscarded(forward.clone()));
        assert_serde_round_trip(&RaftError::<
            TypeConfigSqlite,
            ClientWriteError<TypeConfigSqlite>,
        >::APIError(ClientWriteError::ForwardToLeader(
            forward.clone(),
        )));
        // `LinearizableReadError` has no `PartialEq` in openraft, so its shape is covered by the
        // `PartialEq` half of the answer types above and by the socket bytes.

        for error in [
            StreamingError::<TypeConfigSqlite>::Closed(ReplicationClosed::new("leader gone")),
            StreamingError::StorageError(storage_error("disk full")),
            StreamingError::Timeout(timeout_fixture()),
            StreamingError::Unreachable(Unreachable::from_string("peer gone")),
            StreamingError::Network(NetworkError::from_string("connection reset")),
        ] {
            assert_serde_round_trip(&error);
        }

        for error in [
            TransferLeaderError::<TypeConfigSqlite>::VoteChanged {
                expected: vote,
                actual: vote_fixture(),
            },
            TransferLeaderError::<TypeConfigSqlite>::LogNotFlushed {
                expected: Some(log_id),
                actual: None,
            },
        ] {
            assert_serde_round_trip(&error);
        }
    }

    #[test]
    fn dto_types_round_trip_on_the_derived_format() {
        let log_id = log_id_fixture();
        assert_dto_round_trip(&DtoLogId::from(log_id));
        assert_dto_round_trip(&DtoLeaderId::from(log_id.leader_id));

        let vote = vote_fixture();
        assert_dto_round_trip(&DtoVote::from(vote));

        let membership = membership_fixture();
        assert_dto_round_trip(&DtoMembership::from(membership.clone()));

        let stored = StoredMembershipOf::<TypeConfigSqlite>::new(Some(log_id), membership.clone());
        assert_dto_round_trip(&DtoStoredMembership::from(stored.clone()));
        assert_dto_round_trip(&DtoSnapshotMeta::from(SnapshotMetaOf::<TypeConfigSqlite> {
            last_log_id: Some(log_id),
            last_membership: stored,
        }));

        let (_, append) = build_append_db();
        assert_dto_round_trip(&append);

        let (_, vote_request) = build_vote_db();
        assert_dto_round_trip(&vote_request);

        for answer in append_answer_fixtures(log_id, vote) {
            assert_dto_round_trip(&DtoAppendEntriesResponse::from(answer));
        }
        assert_dto_round_trip(&DtoVoteResponse::from(
            VoteResponse::<TypeConfigSqlite>::new(vote, Some(log_id), true),
        ));
        assert_dto_round_trip(&DtoSnapshotResponse::from(SnapshotResponse::<
            TypeConfigSqlite,
        >::new(vote)));
        assert_dto_round_trip(&DtoTransferLeaderRequest::from(TransferLeaderRequest::<
            TypeConfigSqlite,
        >::new(
            vote, 3u64, Some(log_id)
        )));

        // The serde leaves ride inside the derived encoding, so their round trip is the leaf
        // bridge being proven, not openraft's serde impls alone.
        for error in [
            RaftError::<TypeConfigSqlite>::Fatal(Fatal::Stopped),
            RaftError::Fatal(Fatal::Panicked),
            RaftError::Fatal(Fatal::StorageError(storage_error("disk full"))),
        ] {
            assert_dto_round_trip(&DtoRaftError(error));
        }
        for error in [
            StreamingError::<TypeConfigSqlite>::Closed(ReplicationClosed::new("leader gone")),
            StreamingError::StorageError(storage_error("disk full")),
            StreamingError::Timeout(timeout_fixture()),
            StreamingError::Unreachable(Unreachable::from_string("peer gone")),
            StreamingError::Network(NetworkError::from_string("connection reset")),
        ] {
            assert_dto_round_trip(&DtoStreamingError(error));
        }
        assert_dto_round_trip(&DtoTransferLeaderError(TransferLeaderError::<
            TypeConfigSqlite,
        >::LogNotFlushed {
            expected: Some(log_id),
            actual: Some(log_id),
        }));
        assert_dto_round_trip(&DtoTransferLeaderError(TransferLeaderError::<
            TypeConfigSqlite,
        >::VoteChanged {
            expected: vote,
            actual: vote_fixture(),
        }));
    }

    /// A timeout a fixture can hand around, with the shape a peer reports on a socket.
    fn timeout_fixture() -> Timeout<TypeConfigSqlite> {
        Timeout {
            action: RPCTypes::Vote,
            id: 1,
            target: 3,
            timeout: std::time::Duration::from_millis(10),
        }
    }

    /// A forward-to-leader answer with the leader it names.
    fn forward_fixture() -> ForwardToLeader<TypeConfigSqlite> {
        ForwardToLeader {
            leader_id: Some(1),
            leader_node: Some(Node {
                id: 1,
                addr_raft: "127.0.0.1:3081".into(),
                addr_api: "127.0.0.1:3080".into(),
            }),
            reason: ForwardReason::default(),
        }
    }

    /// Assert that a value survives a full trip through the DTO and back, from both sides.
    ///
    /// A field openraft adds to a type shows up in the trip that starts on the openraft side,
    /// because the DTO has nowhere to put it. A field it renames does not compile at all.
    fn assert_round_trip<Open, Wire>(raft: &Open, dto: &Wire)
    where
        Open: Clone + PartialEq + std::fmt::Debug + From<Wire>,
        Wire: Clone + PartialEq + std::fmt::Debug + From<Open>,
    {
        let via_dto = Open::from(dto.clone());
        assert_eq!(raft, &via_dto, "openraft - DTO - openraft");
        let via_raft = Wire::from(via_dto.clone());
        assert_eq!(dto, &via_raft, "DTO - openraft - DTO");
    }

    /// The same trip for the shapes whose inbound side is a `TryFrom`: a complete membership
    /// converts, and the trip proves the validation lets a real one through.
    fn assert_try_round_trip<Open, Wire>(raft: &Open, dto: &Wire)
    where
        Open: Clone + PartialEq + std::fmt::Debug + TryFrom<Wire>,
        Open::Error: std::fmt::Debug,
        Wire: Clone + PartialEq + std::fmt::Debug + From<Open>,
    {
        let via_dto = Open::try_from(dto.clone())
            .expect("a membership built from openraft's own converts back");
        assert_eq!(raft, &via_dto, "openraft - DTO - openraft");
        let via_raft = Wire::from(via_dto.clone());
        assert_eq!(dto, &via_raft, "DTO - openraft - DTO");
    }

    #[test]
    fn dto_conversions_round_trip_in_both_directions() {
        let log_id = log_id_fixture();
        assert_round_trip(&log_id, &DtoLogId::from(log_id));

        let vote = vote_fixture();
        assert_round_trip(&vote, &DtoVote::from(vote));

        let membership = membership_fixture();
        assert_try_round_trip(&membership, &DtoMembership::from(membership.clone()));

        let stored = StoredMembershipOf::<TypeConfigSqlite>::new(
            Some(log_id),
            DtoMembership::from(membership.clone())
                .try_into()
                .expect("a complete membership converts"),
        );
        assert_try_round_trip(&stored, &DtoStoredMembership::from(stored.clone()));

        let meta = SnapshotMetaOf::<TypeConfigSqlite> {
            last_log_id: Some(log_id),
            last_membership: stored,
        };
        assert_try_round_trip(&meta, &DtoSnapshotMeta::from(meta.clone()));

        // A heartbeat, a write and a membership change are the three shapes an entry takes. The
        // openraft request has no `PartialEq`, so the trip is taken from the DTO side.
        let (_, append) = build_append_db();
        let back = DtoAppendEntriesRequest::<QueryWrite, DtoMembership>::from(
            AppendEntriesRequest::<TypeConfigSqlite>::try_from(append.clone())
                .expect("a mirrored append converts back"),
        );
        assert_eq!(
            back, append,
            "the DTO trip through openraft changed the message"
        );

        let (vote_request, vote_request_dto) = build_vote_db();
        assert_round_trip(&vote_request, &vote_request_dto);

        for answer in append_answer_fixtures(log_id, vote) {
            assert_round_trip(&answer, &DtoAppendEntriesResponse::from(answer.clone()));
        }

        for granted in [true, false] {
            let response = VoteResponse::<TypeConfigSqlite>::new(vote, Some(log_id), granted);
            assert_round_trip(&response, &DtoVoteResponse::from(response.clone()));
        }

        let response = SnapshotResponse::<TypeConfigSqlite>::new(vote);
        assert_round_trip(&response, &DtoSnapshotResponse::from(response.clone()));

        let handover = TransferLeaderRequest::<TypeConfigSqlite>::new(vote, 3u64, Some(log_id));
        assert_round_trip(&handover, &DtoTransferLeaderRequest::from(handover.clone()));
    }

    fn codec_of_before<T: serde::Serialize>(payload: &T) -> Vec<u8> {
        bincode::serde::encode_to_vec(payload, bincode::config::legacy()).unwrap()
    }

    /// The bytes the wire carries today: our own types through the derived encoder.
    fn dto_bytes<T: Encode>(payload: &T) -> Vec<u8> {
        bincode_next::encode_to_vec(payload, bincode_next::config::legacy()).unwrap()
    }

    /// Prints the base64 of each wire variant's socket bytes so they can be pasted into the
    /// `GOLDEN_*` constants above. Run with `--nocapture`.
    #[test]
    fn dump_wire_goldens() {
        let (name, p) = ("GOLDEN_APPEND_DB", wire_append(build_append_db().1));
        eprintln!("\n=== {name} ===\nconst {name}: &str = \"{}\";", dump(&p));
        let (name, p) = ("GOLDEN_VOTE_DB", wire_vote(build_vote_db().1));
        eprintln!("\n=== {name} ===\nconst {name}: &str = \"{}\";", dump(&p));
        let (name, p) = (
            "GOLDEN_SNAPSHOT_DB",
            RaftStreamRequest::SnapshotDB(build_snapshot_db()),
        );
        eprintln!("\n=== {name} ===\nconst {name}: &str = \"{}\";", dump(&p));
    }

    /// The base64 of one wire value's socket bytes.
    fn dump<T>(p: &T) -> String
    where
        T: Encode,
    {
        let bytes = bincode_next::encode_to_vec(p, bincode_next::config::legacy()).unwrap();
        eprint!("({} bytes) ", bytes.len());
        b64_encode(&bytes)
    }
}
