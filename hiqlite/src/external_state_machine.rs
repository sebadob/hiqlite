//! SQLite state-machine machinery for applications that already own consensus.
//!
//! This module deliberately does **not** construct a Hiqlite Raft group, a
//! network service, membership metadata, or a raw-SQL replication protocol.
//! The caller submits an already-committed, typed operation in global commit
//! order. Hiqlite serializes it on one SQLite writer and persists the caller's
//! checkpoint and bounded response receipt in the same SQLite transaction.
//!
//! `ExternalSqlite` only makes the SQLite mutation, checkpoint, and receipt
//! atomic with each other. It cannot make another storage engine or the
//! caller's consensus log atomic with SQLite. Recovery must compare the last
//! persisted sequence with the caller's durable log and replay as needed.
//!
//! # Commit and retry contract
//!
//! [`CommitSequence`] is the
//! only ordering key and must be dense. The native
//! coordinate `C` is opaque exact identity; it requires `Eq`, never `Ord`.
//! The caller supplies a SHA-256 digest of its versioned canonical command
//! bytes. For every global entry it must call either
//! [`ExternalSqlite::apply_committed`]
//! or
//! [`ExternalSqlite::advance_committed`].
//! Retained exact retries compare the sequence, coordinate, command digest,
//! schemas, entry kind, and receipt codec, then return the stored receipt
//! without running the operation again. Older retries return
//! [`ExternalError::ReceiptUnavailable`].
//!
//! Coordinates are persisted through [`ExternalCodec`],
//! a dependency-free encoding that matches the legacy bincode layout used by
//! earlier releases; most coordinates need only
//! [`external_codec!`](crate::external_codec). Operation outputs are encoded by
//! [`DeterministicSqliteOperation::encode_receipt`]
//! and its decoder, which the protocol owner implements. `C`, the selected output codec, and
//! [`DeterministicSqliteOperation::RECEIPT_CODEC`]
//! must remain backward-decodable for every retained receipt and snapshot.
//! `receipt_schema` is identity evidence for the caller; this first version
//! does not dispatch decoders by schema.
//!
//! # Durability and ownership
//!
//! The default is WAL `synchronous=FULL`: a successful commit includes
//! SQLite's WAL sync. `NORMAL` can lose an acknowledged tail after power loss,
//! so the caller must replay from its durable log. `ReplayableOff` is explicit
//! and any unclean OFF marker requires
//! [`ExternalSqlite::rebuild_projection`].
//! Before a clean shutdown removes the durable marker, every mode is upgraded
//! to FULL, checkpoints/truncates the WAL, closes SQLite, and syncs the database
//! file (plus its directory on Unix). An OS advisory lock prevents two engine
//! owners; restore-in-progress and malformed metadata are marked rebuild-only.
//! [`ExternalSqlite::open`]
//! never deletes or auto-heals the database.
//!
//! # Snapshots
//!
//! Snapshot creation runs SQLite Online Backup behind the sole writer queue,
//! so it captures one exact external frontier and blocks later writes for the
//! copy duration while read-only pooled reads can continue. Online Backup is
//! used instead of `VACUUM INTO` because VACUUM may renumber implicit ROWIDs.
//! A temporary file is published without replacement only after a complete
//! copy, then the file and parent directory are synced on Unix before
//! acknowledgement. Evidence binds
//! format, page size, application/schema/frontier/receipts, byte length, and
//! SHA-256, and contains no membership. The caller owns retention of every
//! completed path returned by
//! [`ExternalSqlite::build_snapshot`];
//! artifacts are
//! not part of an outer manifest until the caller durably records them.
//!
//! Restore stages and validates the full artifact, then rechecks staleness
//! inside the writer queue. Any failure after live restore begins poisons the
//! engine and leaves a rebuild-required marker. Backup/S3 orchestration from
//! Hiqlite's Raft API is intentionally outside this feature.

use crate::reader::{ActorFailure, Queued, ReaderRequest, spawn_read_actors};
use crate::{MAX_READ_POOL_SIZE, default_read_pool_size};
use rusqlite::backup::Progress;
use rusqlite::functions::FunctionFlags;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt::{Debug, Display};
use std::fs::File;
use std::io::{BufReader, Read};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;
use thread_priority::ThreadPriority;
use tokio::sync::{RwLock, oneshot};
use tokio::{fs, task, time};
use tracing::warn;
use uuid::Uuid;

mod codec;

pub use codec::ExternalCodec;

async fn set_path_access(path: &str, mode: u32) -> Result<(), std::io::Error> {
    #[cfg(target_family = "unix")]
    {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, Permissions::from_mode(mode)).await?;
    }
    #[cfg(not(target_family = "unix"))]
    let _ = (path, mode);
    Ok(())
}

/// Opens the writer connection inside a blocking task. Keeping this synchronous makes the
/// caller's guard ownership explicit: the task cannot outlive its owner lock on cancellation.
fn open_external_connection_blocking(
    db_dir: &Path,
    filename: &str,
    synchronous: &'static str,
    prepared_statement_cache_capacity: usize,
) -> Result<Connection, ExternalError> {
    let conn = Connection::open(db_dir.join(filename))?;
    apply_external_write_pragmas(&conn, synchronous, prepared_statement_cache_capacity)?;
    overwrite_non_deterministic_functions(&conn);
    Ok(conn)
}

/// Opens one read connection inside a blocking task. `NO_MUTEX` is the promise that one thread
/// touches one connection: the connection moves into the read actor that owns it. `URI` is what
/// `Connection::open` passes, and it stays, so a `file:`-style path keeps parsing as a URI.
fn open_read_connection_blocking(
    path: &Path,
    prepared_statement_cache_capacity: usize,
) -> Result<Connection, ExternalError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.pragma_update(None, "query_only", true)?;
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.set_prepared_statement_cache_capacity(prepared_statement_cache_capacity);
    // The warm-up belongs to the open: a connection only joins the pool once it has answered a
    // query, so the first read of a caller does not pay for the first page reads of a cold file.
    // It reads the schema because that is the first real page read a connection can make -
    // `SELECT 1` touches no file at all.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(conn)
}

async fn connect_read_conns_once(
    path: &str,
    filename: &str,
    prepared_statement_cache_capacity: usize,
    size: usize,
) -> Result<Vec<Connection>, ExternalError> {
    let path = PathBuf::from(path).join(filename);
    let mut connections = Vec::with_capacity(size);
    for _ in 0..size {
        let path = path.clone();
        connections.push(
            task::spawn_blocking(move || {
                open_read_connection_blocking(&path, prepared_statement_cache_capacity)
            })
            .await??,
        );
    }

    Ok(connections)
}

/// Ends every connection of the read pool and waits for each ack, so every read connection of the
/// node is dropped before the caller opens the database again.
///
/// The wait is best effort, and the grace is its whole length: a read is a caller closure on a
/// connection, nothing can interrupt one mid-query, and a connection whose read never returns
/// therefore survives the restore with the snapshot its read started on.  The restore proceeds in
/// that case and says so out loud.
///
/// A read that was accepted but never started is not left behind: an actor that ends on its
/// shutdown drains the queue, so everything the restore queued past answers with the closed pool.
///
/// Shutdowns go in one at a time, not as a set.  See the loop: an ack is the proof that one
/// specific connection stopped, and a set queued at once lets a leaving actor answer the acks of
/// connections that are still busy.
async fn close_read_actors(actors: Option<flume::Sender<ReaderRequest>>, size: usize) {
    let Some(actors) = actors else {
        return;
    };

    // One grace for the whole set, not one per actor: reads that never return must not multiply the
    // wait by the size of the pool.
    let deadline = Instant::now() + READ_SHUTDOWN_GRACE;

    // One shutdown in the queue at a time, and one ack counted per connection that really stops.
    //
    // Queueing the whole set at once is what made the count lie.  A shutdown is answered by
    // whichever actor takes it, and an actor leaving on its own shutdown drains the queue behind it
    // and answers everything it finds there.  With all of them queued together, a free connection
    // answers the shutdown meant for the one stuck inside a read, every ack comes back answered,
    // and the close opens the database over a read that is still running.
    //
    // A single shutdown in flight cannot be answered by the wrong connection: the actor that takes
    // it is the actor that stops, so its ack is the ack of a connection that is really gone.  An
    // ack that comes back as a closed channel was answered by an actor on its way out and belongs
    // to no connection at all, so it is spent on nothing and the close sends the next one.
    let mut stopped = 0usize;
    let mut unsent = 0usize;
    while stopped < size {
        // Every actor is gone, so every connection is closed already and the disconnect below is
        // all that is left to do.
        if actors.is_disconnected() {
            stopped = size;
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        // A queue that is full of queued reads has no slot left for a shutdown, and the actors that
        // took their reads are not coming back to take one: the reads they hold are exactly what
        // keeps them away.  A blocking send would then never return, so those connections are
        // ended by the disconnect below instead.
        let (ack, rx) = oneshot::channel();
        if actors.try_send(ReaderRequest::Shutdown(ack)).is_err() {
            unsent = size - stopped;
            break;
        }
        match time::timeout(remaining, rx).await {
            Ok(Ok(())) => stopped += 1,
            Ok(Err(_)) => {}
            // The grace is over.  The connections left are inside reads that must not gate the
            // restore forever, so the close stops waiting and names how many are left.
            Err(_) => break,
        }
    }

    let parked = size - stopped - unsent;
    if unsent > 0 {
        warn!(
            "{unsent} of {size} read pool connections never got their shutdown: the queue behind \
             them was full, and the disconnect closes them as soon as their current read returns"
        );
    }
    if parked > 0 {
        warn!(
            "{parked} of {size} read pool connections are still inside their read: they stay open \
             until those reads return, the restore does not wait past its {READ_SHUTDOWN_GRACE:?} \
             grace, and a read that is inside its query keeps the rows it started on"
        );
    }
    drop(actors);
}

fn apply_external_write_pragmas(
    conn: &Connection,
    synchronous: &str,
    prepared_statement_cache_capacity: usize,
) -> Result<(), rusqlite::Error> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", synchronous)?;
    conn.pragma_update(None, "page_size", 4096)?;
    conn.pragma_update(None, "journal_size_limit", 16384)?;
    conn.pragma_update(None, "wal_autocheckpoint", 4_000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    conn.pragma_update(None, "optimize", "0x10002")?;
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.set_prepared_statement_cache_capacity(prepared_statement_cache_capacity);
    Ok(())
}

fn overwrite_non_deterministic_functions(conn: &Connection) {
    const FORBIDDEN: &[&str] = &[
        "date",
        "datetime",
        "julianday",
        "now",
        "random",
        "randomblob",
        "strftime",
        "time",
        "timediff",
        "unixepoch",
    ];
    for &name in FORBIDDEN {
        conn.create_scalar_function(
            name,
            -1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            move |_| -> rusqlite::Result<String> {
                panic!(
                    "forbidden usage of `{name}()` - non-deterministic functions must never be used for committed writes"
                )
            },
        )
        .expect("cannot register non-deterministic function guard");
    }
}

fn restore_snapshot(conn: &mut Connection, path: &Path) -> Result<(), rusqlite::Error> {
    conn.restore(
        "main",
        path,
        Some(|progress: Progress| {
            let _ = progress;
        }),
    )
}

thread_local! {
    static INTERNAL_SQLITE_PHASE: Cell<u32> = const { Cell::new(0) };
}

/// On-disk format version of external state-machine metadata and receipts.
pub const EXTERNAL_FORMAT_VERSION: u16 = 1;

/// SQLite artifact format produced by [`ExternalSqlite::build_snapshot`].
///
/// Outer snapshot manifests may persist this value to bind their file
/// inventory without duplicating a private engine literal.
pub const EXTERNAL_SQLITE_SNAPSHOT_FORMAT: &str = "sqlite3-online-backup/page-image-v1";

const METADATA_TABLE: &str = "_hiqlite_external_state";
const RECEIPTS_TABLE: &str = "_hiqlite_external_receipts";
const ADVANCE_RECEIPT_CODEC: &str = "hiqlite/advance-v1";
const MAX_RECEIPT_RETENTION: usize = 1_000_000;
const MAX_RECEIPT_BYTES: usize = 16 * 1024 * 1024;
const MAX_PREPARED_STATEMENTS: usize = 1_000_000;
/// How long a read actor may take to leave its read before closing the read set says out loud that
/// it is still waiting.  A read that never returns parks its actor, and that actor's connection is
/// the one thing a restore must not let survive, so the wait stays and only the stall gets a voice.
/// An external read is a caller closure on a connection, not a statement: the actor can time it,
/// and the most it can name is the kind of work it was.
const EXTERNAL_READ_STATEMENT: &str = "the external state machine's read closure";

const READ_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const DIRTY_FULL: &[u8] = b"active-full\n";
const DIRTY_NORMAL: &[u8] = b"active-normal\n";
const DIRTY_OFF: &[u8] = b"active-replayable-off\n";
const DIRTY_POISONED: &[u8] = b"restore-in-progress\n";

/// Dense ordering key for the external state machine.
///
/// The first accepted value is configured with
/// [`ExternalSqliteOptions::initial_sequence`]. Every later entry must be
/// exactly the previous value plus one. The caller's native Raft coordinate is
/// stored separately and compared for exact retry identity, never ordering.
#[derive(
    Debug, Clone, Copy, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
pub struct CommitSequence(pub u64);

impl CommitSequence {
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    fn checked_next(self) -> Result<Self, ExternalError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(ExternalError::SequenceOverflow)
    }
}

impl Display for CommitSequence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

/// A SHA-256 digest used to bind canonical commands, receipts, and snapshots.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Sha256Digest(pub [u8; 32]);

impl Sha256Digest {
    /// Hashes caller-owned canonical bytes.
    ///
    /// Hiqlite does not define a canonical command encoding. The caller must
    /// version that encoding and produce identical bytes for an exact retry.
    pub fn of(bytes: impl AsRef<[u8]>) -> Self {
        Self(Sha256::digest(bytes.as_ref()).into())
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Identity and schema evidence for one caller-committed log entry.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ExternalCommit<C> {
    /// Dense global state-machine order.
    pub sequence: CommitSequence,
    /// Exact caller-native coordinate, such as term/leader/index.
    pub coordinate: C,
    /// SHA-256 of the caller's stable canonical command bytes.
    pub command_digest: Sha256Digest,
    /// Caller-owned version of the SQLite application schema after this entry.
    pub state_schema: u64,
    /// Caller-owned version of the serialized response receipt.
    pub receipt_schema: u64,
}

impl<C> ExternalCommit<C> {
    pub fn new(
        sequence: CommitSequence,
        coordinate: C,
        command_digest: Sha256Digest,
        state_schema: u64,
        receipt_schema: u64,
    ) -> Self {
        Self {
            sequence,
            coordinate,
            command_digest,
            state_schema,
            receipt_schema,
        }
    }
}

/// Whether a checkpoint applied a typed operation or explicitly advanced over
/// a committed entry that did not mutate this SQLite lane.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ExternalEntryKind {
    Operation,
    Advance,
}

impl ExternalEntryKind {
    fn as_i64(self) -> i64 {
        match self {
            Self::Operation => 1,
            Self::Advance => 2,
        }
    }

    fn from_i64(value: i64) -> Result<Self, ExternalError> {
        match value {
            1 => Ok(Self::Operation),
            2 => Ok(Self::Advance),
            _ => Err(ExternalError::InvalidMetadata(format!(
                "unknown external entry kind {value}"
            ))),
        }
    }
}

/// Durable evidence for the latest globally applied entry.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ExternalApplied<C> {
    pub commit: ExternalCommit<C>,
    pub kind: ExternalEntryKind,
    pub receipt_digest: Sha256Digest,
}

impl<C> ExternalApplied<C> {
    /// Creates applied-entry evidence for reconstruction from a caller-owned
    /// outer snapshot manifest.
    pub fn new(
        commit: ExternalCommit<C>,
        kind: ExternalEntryKind,
        receipt_digest: Sha256Digest,
    ) -> Self {
        Self {
            commit,
            kind,
            receipt_digest,
        }
    }
}

/// A deterministic, typed operation interpreted by the caller.
///
/// Infrastructure failures should be returned as `Err`. They roll back the
/// SQLite transaction and do not consume the sequence. Deterministic business
/// rejections must be represented inside `Ok(Output)` so the committed entry
/// advances and the same response can be recovered after a lost reply.
pub trait DeterministicSqliteOperation: Send + 'static {
    type Output: Send + 'static;
    type Error: Send + 'static;

    /// Stable caller-owned receipt codec name and version.
    const RECEIPT_CODEC: &'static str;

    ///
    /// # Errors
    ///
    /// An infrastructure failure: a statement that cannot be prepared, a transaction that
    /// cannot be written, an SQLite error on the connection. Such an `Err` rolls the
    /// transaction back and does not consume the sequence. A deterministic business rejection
    /// is always `Ok`.
    fn apply(self, transaction: &Transaction<'_>) -> Result<Self::Output, Self::Error>;

    /// Encodes the durable lost-response receipt.
    ///
    /// Outputs that implement [`ExternalCodec`] can return
    /// `Ok(output.to_external_bytes())`.
    ///
    /// # Errors
    ///
    /// The codec failure string of an output that cannot be encoded into a durable receipt.
    fn encode_receipt(output: &Self::Output) -> Result<Vec<u8>, String>;

    /// Decodes one durable lost-response receipt.
    ///
    /// Outputs that implement [`ExternalCodec`] can return
    /// `Self::Output::from_external_bytes(bytes)`.
    ///
    /// # Errors
    ///
    /// The codec failure string of bytes that are not a valid receipt for `Self::Output`.
    fn decode_receipt(bytes: &[u8]) -> Result<Self::Output, String>;
}

/// Result of a new application or an exact retained retry.
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum ApplyOutcome<T> {
    Applied(T),
    Recovered(T),
}

/// SQLite acknowledgement durability for external commits.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExternalDurability {
    /// SQLite WAL `synchronous=FULL`. A successful commit waits for the WAL to
    /// reach durable storage according to SQLite and the platform VFS.
    #[default]
    Full,
    /// SQLite WAL `synchronous=NORMAL`. The database remains consistent, but a
    /// power loss may roll back a recently acknowledged transaction. The
    /// caller must compare/replay from its durable consensus log.
    Normal,
    /// SQLite `synchronous=OFF`. This is only for a disposable projection that
    /// the caller will rebuild from a durable snapshot/log after an unclean
    /// shutdown. It is never selected implicitly.
    ReplayableOff,
}

impl ExternalDurability {
    fn pragma_value(self) -> &'static str {
        match self {
            Self::Full => "FULL",
            Self::Normal => "NORMAL",
            Self::ReplayableOff => "OFF",
        }
    }

    fn expected_pragma_value(self) -> i64 {
        match self {
            Self::Full => 2,
            Self::Normal => 1,
            Self::ReplayableOff => 0,
        }
    }

    fn dirty_marker(self) -> &'static [u8] {
        match self {
            Self::Full => DIRTY_FULL,
            Self::Normal => DIRTY_NORMAL,
            Self::ReplayableOff => DIRTY_OFF,
        }
    }
}

/// Configuration for an external SQLite state machine.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExternalSqliteOptions {
    /// Parent directory. External files live below `external_state_machine/`.
    pub data_dir: PathBuf,
    /// SQLite file name inside the managed database directory.
    pub filename: String,
    /// Stable caller-owned identity used to reject snapshots from another app.
    pub application_id: String,
    /// First dense sequence accepted by an empty state machine.
    pub initial_sequence: CommitSequence,
    /// Application schema before the first entry is applied.
    pub initial_state_schema: u64,
    pub prepared_statement_cache_capacity: usize,
    pub read_pool_size: usize,
    /// The queue wait at which the node logs that its read pool is saturated.
    ///
    /// Defaults to 100ms.
    pub saturated_pool_threshold: Duration,
    /// The time a read may run on its connection before the node logs it as a slow query.
    ///
    /// An external state machine's reads are caller closures, not statements, so a slow one is
    /// named by its kind, not by SQL.  Defaults to 1s.
    pub slow_query_threshold: Duration,
    /// Number of contiguous response receipts retained for exact retries.
    pub receipt_retention: usize,
    /// Maximum encoded size of any one response receipt.
    pub max_receipt_bytes: usize,
    /// Defaults to [`ExternalDurability::Full`].
    pub durability: ExternalDurability,
}

impl ExternalSqliteOptions {
    pub fn new(data_dir: impl Into<PathBuf>, application_id: impl Into<String>) -> Self {
        Self {
            data_dir: data_dir.into(),
            filename: "external.sqlite".to_string(),
            application_id: application_id.into(),
            initial_sequence: CommitSequence(1),
            initial_state_schema: 1,
            prepared_statement_cache_capacity: 128,
            read_pool_size: default_read_pool_size(),
            saturated_pool_threshold: Duration::from_millis(100),
            slow_query_threshold: Duration::from_secs(1),
            receipt_retention: 1024,
            max_receipt_bytes: 64 * 1024,
            durability: ExternalDurability::Full,
        }
    }

    fn validate(&self) -> Result<(), ExternalError> {
        if self.data_dir.to_str().is_none() {
            return Err(ExternalError::InvalidOptions(
                "data_dir must be valid UTF-8 for hiqlite 0.14 path handling".to_string(),
            ));
        }
        if self.application_id.is_empty() || self.application_id.len() > 256 {
            return Err(ExternalError::InvalidOptions(
                "application_id must contain 1..=256 bytes".to_string(),
            ));
        }
        if !matches!(
            Path::new(&self.filename).components().next(),
            Some(std::path::Component::Normal(_))
        ) || Path::new(&self.filename).components().count() != 1
        {
            return Err(ExternalError::InvalidOptions(
                "filename must be one non-empty path component".to_string(),
            ));
        }
        if self.saturated_pool_threshold.is_zero() {
            return Err(ExternalError::InvalidOptions(
                "saturated_pool_threshold must be larger than zero".to_string(),
            ));
        }
        if self.slow_query_threshold.is_zero() {
            return Err(ExternalError::InvalidOptions(
                "slow_query_threshold must be larger than zero".to_string(),
            ));
        }
        if !(1..=MAX_READ_POOL_SIZE).contains(&self.read_pool_size) {
            return Err(ExternalError::InvalidOptions(format!(
                "read_pool_size must be in 1..={MAX_READ_POOL_SIZE}"
            )));
        }
        if !(1..=MAX_RECEIPT_RETENTION).contains(&self.receipt_retention) {
            return Err(ExternalError::InvalidOptions(format!(
                "receipt_retention must be in 1..={MAX_RECEIPT_RETENTION}"
            )));
        }
        if !(1..=MAX_RECEIPT_BYTES).contains(&self.max_receipt_bytes) {
            return Err(ExternalError::InvalidOptions(format!(
                "max_receipt_bytes must be in 1..={MAX_RECEIPT_BYTES}"
            )));
        }
        if self.prepared_statement_cache_capacity > MAX_PREPARED_STATEMENTS {
            return Err(ExternalError::InvalidOptions(format!(
                "prepared_statement_cache_capacity must be <= {MAX_PREPARED_STATEMENTS}"
            )));
        }
        Ok(())
    }
}

/// Portable evidence bound to a completed SQLite snapshot file.
///
/// It intentionally contains no consensus membership. A caller should embed
/// this value in its own outer snapshot manifest and verify it again on install.
/// Its Serde representation is not a stable wire-format promise; callers that
/// persist evidence should map it into a versioned format they own.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ExternalSnapshotEvidence<C> {
    pub format_version: u16,
    pub snapshot_format: String,
    pub snapshot_id: String,
    pub application_id: String,
    pub initial_sequence: CommitSequence,
    pub initial_state_schema: u64,
    pub receipt_codec: String,
    pub checkpoint: Option<ExternalApplied<C>>,
    pub receipt_floor: Option<CommitSequence>,
    pub receipt_retention: u64,
    pub max_receipt_bytes: u64,
    pub sqlite_page_size: u32,
    pub sqlite_bytes: u64,
    pub sqlite_sha256: Sha256Digest,
}

impl<C> ExternalSnapshotEvidence<C> {
    /// Reconstructs engine evidence from a caller-owned, versioned outer
    /// snapshot manifest.
    ///
    /// The engine's `Serialize` representation is descriptive, not a promised
    /// stable wire format. Protocol owners should persist their own frozen
    /// representation and use this constructor when validating or installing
    /// an artifact. Snapshot validation rejects incompatible values.
    #[allow(clippy::too_many_arguments)]
    pub fn from_manifest(
        format_version: u16,
        snapshot_format: String,
        snapshot_id: String,
        application_id: String,
        initial_sequence: CommitSequence,
        initial_state_schema: u64,
        receipt_codec: String,
        checkpoint: Option<ExternalApplied<C>>,
        receipt_floor: Option<CommitSequence>,
        receipt_retention: u64,
        max_receipt_bytes: u64,
        sqlite_page_size: u32,
        sqlite_bytes: u64,
        sqlite_sha256: Sha256Digest,
    ) -> Self {
        Self {
            format_version,
            snapshot_format,
            snapshot_id,
            application_id,
            initial_sequence,
            initial_state_schema,
            receipt_codec,
            checkpoint,
            receipt_floor,
            receipt_retention,
            max_receipt_bytes,
            sqlite_page_size,
            sqlite_bytes,
            sqlite_sha256,
        }
    }
}

/// A completed, caller-staged snapshot and its exact evidence.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExternalSnapshot<C> {
    pub evidence: ExternalSnapshotEvidence<C>,
    pub path: PathBuf,
}

impl<C> ExternalSnapshot<C> {
    pub fn new(evidence: ExternalSnapshotEvidence<C>, path: impl Into<PathBuf>) -> Self {
        Self {
            evidence,
            path: path.into(),
        }
    }
}

/// Engine and validation failures that never consume a commit sequence.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ExternalError {
    #[error("external state machine is already open or was not shut down cleanly: {0}")]
    Locked(PathBuf),
    #[error("external projection must be rebuilt from a validated snapshot/log: {0}")]
    RebuildRequired(PathBuf),
    #[error("external projection does not require a rebuild: {0}")]
    RebuildNotRequired(PathBuf),
    #[error("existing projection cannot be adopted: {0}")]
    AdoptionNotAllowed(String),
    #[error("external state-machine options are invalid: {0}")]
    InvalidOptions(String),
    #[error("external state-machine metadata is missing")]
    MissingMetadata,
    #[error("external state-machine metadata is invalid: {0}")]
    InvalidMetadata(String),
    #[error("unsupported external state-machine format {0}")]
    UnsupportedFormat(u16),
    #[error("external state-machine configuration does not match persisted metadata: {0}")]
    ConfigurationMismatch(String),
    #[error("expected commit sequence {expected}, received {received}")]
    SequenceGap {
        expected: CommitSequence,
        received: CommitSequence,
    },
    #[error("commit sequence {received} is before configured initial sequence {initial}")]
    SequenceBeforeInitial {
        initial: CommitSequence,
        received: CommitSequence,
    },
    #[error("commit sequence overflow")]
    SequenceOverflow,
    #[error("commit identity conflicts with retained sequence {0}")]
    CommitConflict(CommitSequence),
    #[error("response receipt for sequence {0} is outside the retained window")]
    ReceiptUnavailable(CommitSequence),
    #[error("encoded response receipt has {actual} bytes, maximum is {maximum}")]
    ReceiptTooLarge { actual: usize, maximum: usize },
    #[error("serialization failed: {0}")]
    Serialization(String),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("external state-machine setup failed: {0}")]
    Setup(String),
    #[error("read pool error: {0}")]
    Pool(String),
    #[error("read pool: a read panicked: {0}")]
    ReadPanic(String),
    #[error("blocking task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("external writer is no longer available")]
    WriterClosed,
    #[error("external writer stopped before replying")]
    WriterStopped,
    #[error("external writer was poisoned and requires projection rebuild: {0}")]
    WriterPoisoned(String),
    #[error("snapshot evidence does not match its SQLite file: {0}")]
    SnapshotMismatch(String),
    #[error("snapshot destination already exists: {0}")]
    SnapshotDestinationExists(PathBuf),
    #[error("snapshot checkpoint is older than the live checkpoint")]
    StaleSnapshot,
}

/// A typed operation failure or an engine failure.
#[derive(Debug)]
pub enum ExternalApplyError<E> {
    Operation(E),
    Engine(ExternalError),
}

impl<E: Display> Display for ExternalApplyError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Operation(err) => write!(f, "deterministic operation failed: {err}"),
            Self::Engine(err) => Display::fmt(err, f),
        }
    }
}

impl<E: Debug + Display> std::error::Error for ExternalApplyError<E> {}

impl<E> From<ExternalError> for ExternalApplyError<E> {
    fn from(value: ExternalError) -> Self {
        Self::Engine(value)
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct StoredState<C> {
    application_id: String,
    initial_sequence: CommitSequence,
    initial_state_schema: u64,
    receipt_codec: String,
    receipt_retention: usize,
    max_receipt_bytes: usize,
    last_applied: Option<ExternalApplied<C>>,
    receipt_floor: Option<CommitSequence>,
    snapshot_id: Option<String>,
}

#[derive(Debug)]
struct StoredReceipt<C> {
    commit: ExternalCommit<C>,
    kind: ExternalEntryKind,
    codec: String,
    receipt: Vec<u8>,
    receipt_digest: Sha256Digest,
}

type ApplyThunk<C> =
    Box<dyn FnOnce(&mut Connection, &mut StoredState<C>) -> Option<ExternalError> + Send>;

enum WriterRequest<C> {
    Apply(ApplyThunk<C>),
    State(oneshot::Sender<StoredState<C>>),
    Snapshot {
        snapshot_id: String,
        path: PathBuf,
        ack: oneshot::Sender<Result<StoredState<C>, ExternalError>>,
    },
    Restore {
        path: PathBuf,
        evidence: Box<ExternalSnapshotEvidence<C>>,
        ack: oneshot::Sender<Result<ExternalSnapshotEvidence<C>, ExternalError>>,
    },
    #[cfg(test)]
    Synchronous(oneshot::Sender<Result<i64, ExternalError>>),
    Shutdown(oneshot::Sender<Result<(), ExternalError>>),
}

struct InitLock {
    path: PathBuf,
    armed: bool,
}

impl InitLock {
    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Runs marker cleanup while the owner lock is still held. The flag is cleared even when
    /// removal fails, matching the best-effort `Drop` behavior and preventing a second attempt
    /// from deleting a marker another owner may have written.
    fn cleanup(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
            self.armed = false;
        }
    }
}

impl Drop for InitLock {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// The owner lock and the initial-marker guard, owned by one blocking open phase or by the writer
/// thread after a successful handoff. `Drop` cleans the marker before the owner lock is released,
/// so a concurrent opener can never observe a marker-less projection while cleanup is still
/// running.
struct OpenGuards {
    init_lock: InitLock,
    _owner_lock: File,
}

impl OpenGuards {
    fn new(owner_lock: File, dirty_path: PathBuf, armed: bool) -> Self {
        Self {
            init_lock: InitLock {
                path: dirty_path,
                armed,
            },
            _owner_lock: owner_lock,
        }
    }

    fn disarm_init(&mut self) {
        self.init_lock.disarm();
    }
}

impl Drop for OpenGuards {
    fn drop(&mut self) {
        self.init_lock.cleanup();
    }
}

struct PreparedOpen {
    guards: OpenGuards,
    db_existed: bool,
}

/// All resources returned by the blocking open phase. Field order is intentional: when a detached
/// task's result is dropped after its receiver was cancelled, SQLite connections close before the
/// owner lock and initial-marker guard are released.
struct OpenedExternal<C> {
    conn: Connection,
    read_conns: Vec<Connection>,
    state: StoredState<C>,
    guards: OpenGuards,
}

/// Single-writer SQLite state machine driven by an existing consensus layer.
pub struct ExternalSqlite<C, O> {
    read_actors: Arc<RwLock<Option<flume::Sender<ReaderRequest>>>>,
    read_config: ExternalReadConfig,
    write_tx: flume::Sender<WriterRequest<C>>,
    snapshots_dir: PathBuf,
    _operation: PhantomData<fn(O)>,
}

#[derive(Clone)]
struct ExternalReadConfig {
    db_dir: String,
    filename: String,
    prepared_statement_cache_capacity: usize,
    size: usize,
    saturated_pool_threshold: Duration,
    slow_query_threshold: Duration,
}

impl<C, O> ExternalSqlite<C, O>
where
    C: Clone + Debug + Eq + ExternalCodec + Send + 'static,
    O: DeterministicSqliteOperation,
{
    /// Opens the external engine without creating any Raft or network runtime.
    ///
    /// A held OS owner lock fails closed. A dirty OFF/restore marker requires
    /// explicit rebuild. This never invokes Hiqlite's Raft auto-heal behavior.
    ///
    /// # Errors
    ///
    /// [`ExternalError::InvalidOptions`] for options that do not validate,
    /// [`ExternalError::Locked`] for a projection an owner holds,
    /// [`ExternalError::RebuildRequired`] for a projection with a dirty marker,
    /// [`ExternalError::ConfigurationMismatch`], [`ExternalError::InvalidMetadata`] and
    /// [`ExternalError::UnsupportedFormat`] for persisted metadata that does not fit, and
    /// [`ExternalError::Io`], [`ExternalError::Setup`] and [`ExternalError::Sqlite`] for the
    /// directory, the lock file and the database.
    pub async fn open(options: ExternalSqliteOptions) -> Result<Self, ExternalError> {
        Self::open_inner(options, false, false).await
    }

    /// Explicitly deletes a projection for which [`Self::open`] returned
    /// [`ExternalError::RebuildRequired`], then opens an empty engine so the
    /// caller can install a validated snapshot/replay. Completed snapshot
    /// files are preserved. This is never called by [`Self::open`].
    ///
    /// # Errors
    ///
    /// Everything [`Self::open`] answers, plus [`ExternalError::RebuildNotRequired`] when the
    /// projection has no dirty marker - a healthy projection is never deleted this way.
    pub async fn rebuild_projection(options: ExternalSqliteOptions) -> Result<Self, ExternalError> {
        Self::open_inner(options, true, false).await
    }

    /// Explicitly adopts a quiescent existing SQLite projection.
    ///
    /// The database must already exist at the managed path, contain no
    /// external-state-machine metadata, pass `quick_check`, and have no dirty
    /// marker from an earlier external owner. This operation records an empty
    /// external frontier; the caller is responsible for proving that the
    /// adopted application state is the agreed initial state.
    ///
    /// # Errors
    ///
    /// Everything [`Self::open`] answers, plus [`ExternalError::AdoptionNotAllowed`] for a
    /// database that does not exist at the managed path, carries external state-machine
    /// metadata, does not pass `quick_check`, or has a dirty marker of an earlier owner.
    pub async fn adopt_existing_projection(
        options: ExternalSqliteOptions,
    ) -> Result<Self, ExternalError> {
        Self::open_inner(options, false, true).await
    }

    /// Acquires the owner lock and prepares the initial marker in one blocking phase. The guards
    /// stay inside this task until it returns, so cancelling the async open cannot release them
    /// while this phase is still touching the projection.
    fn prepare_open_blocking(
        options: &ExternalSqliteOptions,
        rebuild_projection: bool,
        adopt_existing: bool,
        base_dir: &Path,
        db_dir: &Path,
        dirty_path: &Path,
    ) -> Result<PreparedOpen, ExternalError> {
        let owner_path = base_dir.join("owner.lock");
        let owner_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&owner_path)?;
        match owner_lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(ExternalError::Locked(owner_path));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
        }
        sync_file_and_parent_blocking(&owner_path)?;

        let dirty_existed = std::fs::exists(dirty_path)?;
        let rebuild_required = dirty_existed
            && !matches!(
                std::fs::read(dirty_path)?.as_slice(),
                DIRTY_FULL | DIRTY_NORMAL
            );

        if adopt_existing && dirty_existed {
            return Err(ExternalError::AdoptionNotAllowed(
                "an external dirty marker already exists".to_string(),
            ));
        }
        if rebuild_projection {
            if !rebuild_required {
                return Err(ExternalError::RebuildNotRequired(dirty_path.to_path_buf()));
            }
            remove_projection_files_blocking(db_dir, &options.filename)?;
        } else if rebuild_required {
            return Err(ExternalError::RebuildRequired(dirty_path.to_path_buf()));
        }

        let guards = OpenGuards::new(owner_lock, dirty_path.to_path_buf(), !dirty_existed);
        write_dirty_marker(dirty_path, options.durability.dirty_marker())?;

        let db_existed = std::fs::metadata(db_dir.join(&options.filename)).is_ok();
        if adopt_existing && !db_existed {
            return Err(ExternalError::AdoptionNotAllowed(
                "the managed SQLite database does not exist".to_string(),
            ));
        }

        Ok(PreparedOpen { guards, db_existed })
    }

    /// Runs every SQLite operation of the open in one blocking phase. `guards` is declared before
    /// the connections on purpose: early returns drop those connections first, and a detached
    /// successful result drops them in `OpenedExternal` field order before releasing the guards.
    fn open_blocking(
        prepared: PreparedOpen,
        options: &ExternalSqliteOptions,
        db_dir: &Path,
        dirty_path: &Path,
        adopt_existing: bool,
    ) -> Result<OpenedExternal<C>, ExternalError> {
        let PreparedOpen {
            mut guards,
            db_existed,
        } = prepared;

        if db_existed {
            // The preflight opens a read-only SQLite connection and runs `quick_check` or metadata
            // validation. The poisoned-marker write on failure is blocking std file work too.
            let preflight_db = db_dir.join(&options.filename);
            let preflight_result = (|| {
                let preflight = Connection::open_with_flags(
                    &preflight_db,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                        | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                )?;
                if adopt_existing {
                    if metadata_table_exists(&preflight)? {
                        return Err(ExternalError::AdoptionNotAllowed(
                            "external metadata already exists".to_string(),
                        ));
                    }
                    let quick_check: String =
                        preflight.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
                    if quick_check != "ok" {
                        return Err(ExternalError::AdoptionNotAllowed(format!(
                            "SQLite quick_check returned {quick_check}"
                        )));
                    }
                } else {
                    require_metadata_table(&preflight)?;
                    let state = load_state::<C>(&preflight)?;
                    validate_configuration(&state, options, O::RECEIPT_CODEC)?;
                    validate_receipts::<C, O>(&preflight, &state)?;
                }
                Ok::<(), ExternalError>(())
            })();
            if let Err(err) = preflight_result {
                if requires_projection_rebuild(&err) {
                    // Disarm from the original preflight error before any marker I/O. If only the
                    // marker sync fails after its bytes were written, cleanup must not erase the
                    // poison gate on the next startup.
                    guards.disarm_init();
                    if let Err(marker_err) = write_dirty_marker(dirty_path, DIRTY_POISONED) {
                        return Err(ExternalError::Setup(format!(
                            "preflight failed with {err}. Writing the poison marker also failed: \
                             {marker_err}"
                        )));
                    }
                }
                return Err(err);
            }
        }

        let conn = open_external_connection_blocking(
            db_dir,
            &options.filename,
            options.durability.pragma_value(),
            options.prepared_statement_cache_capacity,
        )
        .map_err(|err| ExternalError::Setup(err.to_string()))?;

        let actual_sync: i64 = conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
        if actual_sync != options.durability.expected_pragma_value() {
            return Err(ExternalError::ConfigurationMismatch(format!(
                "requested synchronous={:?}, SQLite reported {actual_sync}",
                options.durability
            )));
        }

        if db_existed && !adopt_existing {
            require_metadata_table(&conn)?;
        } else {
            create_metadata_tables(&conn, options, O::RECEIPT_CODEC)?;
        }
        let state = load_state::<C>(&conn)?;
        validate_configuration(&state, options, O::RECEIPT_CODEC)?;
        validate_receipts::<C, O>(&conn, &state)?;

        let db_path = db_dir.join(&options.filename);
        let mut read_conns = Vec::with_capacity(options.read_pool_size);
        for _ in 0..options.read_pool_size {
            read_conns.push(
                open_read_connection_blocking(&db_path, options.prepared_statement_cache_capacity)
                    .map_err(|err| ExternalError::Pool(err.to_string()))?,
            );
        }

        Ok(OpenedExternal {
            conn,
            read_conns,
            state,
            guards,
        })
    }

    async fn open_inner(
        options: ExternalSqliteOptions,
        rebuild_projection: bool,
        adopt_existing: bool,
    ) -> Result<Self, ExternalError> {
        options.validate()?;

        let base_dir = options.data_dir.join("external_state_machine");
        let db_dir = base_dir.join("db");
        let snapshots_dir = base_dir.join("snapshots");
        fs::create_dir_all(&db_dir).await?;
        fs::create_dir_all(&snapshots_dir).await?;
        set_path_access(base_dir.to_string_lossy().as_ref(), 0o700)
            .await
            .map_err(|err| ExternalError::Setup(err.to_string()))?;
        set_path_access(db_dir.to_string_lossy().as_ref(), 0o700)
            .await
            .map_err(|err| ExternalError::Setup(err.to_string()))?;
        set_path_access(snapshots_dir.to_string_lossy().as_ref(), 0o700)
            .await
            .map_err(|err| ExternalError::Setup(err.to_string()))?;

        let dirty_path = base_dir.join("dirty");
        let active_marker = options.durability.dirty_marker();

        // Phase 1 owns the owner lock and initial-marker guard from acquisition through the
        // initial marker write. Phase 2 takes both guards and keeps them until every SQLite
        // connection has been set up. Dropping either async JoinHandle therefore detaches work
        // that still owns the locks, rather than releasing them under a running SQLite task.
        let prepare_options = options.clone();
        let prepare_db_dir = db_dir.clone();
        let prepare_dirty_path = dirty_path.clone();
        let prepared = task::spawn_blocking(move || {
            Self::prepare_open_blocking(
                &prepare_options,
                rebuild_projection,
                adopt_existing,
                &base_dir,
                &prepare_db_dir,
                &prepare_dirty_path,
            )
        })
        .await??;

        let open_options = options.clone();
        let open_db_dir = db_dir.clone();
        let open_dirty_path = dirty_path.clone();
        let opened = task::spawn_blocking(move || {
            Self::open_blocking(
                prepared,
                &open_options,
                &open_db_dir,
                &open_dirty_path,
                adopt_existing,
            )
        })
        .await??;

        let db_dir_text = db_dir.to_string_lossy().into_owned();
        let (read_actors, _) = spawn_read_actors(
            opened.read_conns,
            options.saturated_pool_threshold,
            options.slow_query_threshold,
            // A slow external read is named by [`EXTERNAL_READ_STATEMENT`], a constant, so its log
            // line carries nothing a caller put into it and needs no `log_slow_queries` knob.
            true,
        );

        let db_path = db_dir.join(&options.filename);
        // The writer disarms the initial guard when it takes ownership. There is no await between
        // this handoff and returning the engine, so cancellation cannot split the two.
        let write_tx = spawn_external_writer::<C, O>(
            opened.conn,
            opened.state,
            dirty_path,
            db_path,
            active_marker,
            opened.guards,
        );

        Ok(Self {
            read_actors: Arc::new(RwLock::new(Some(read_actors))),
            read_config: ExternalReadConfig {
                db_dir: db_dir_text,
                filename: options.filename,
                prepared_statement_cache_capacity: options.prepared_statement_cache_capacity,
                size: options.read_pool_size,
                saturated_pool_threshold: options.saturated_pool_threshold,
                slow_query_threshold: options.slow_query_threshold,
            },
            write_tx,
            snapshots_dir,
            _operation: PhantomData,
        })
    }

    /// Applies a typed operation at the next global sequence.
    ///
    /// An exact retained retry returns [`ApplyOutcome::Recovered`] without
    /// executing the operation. Reusing a sequence with a different native
    /// coordinate, command digest, schema, entry kind, or receipt codec fails.
    ///
    /// # Errors
    ///
    /// The [`ExternalError::WriterClosed`] of a writer that is gone, the
    /// [`ExternalError::WriterStopped`] of a writer that stopped before answering, the
    /// [`ExternalError::WriterPoisoned`] of a projection that failed its reconcile, and the
    /// sequence errors of the commit: [`ExternalApplyError`] over
    /// [`ExternalError::SequenceGap`], [`ExternalError::SequenceBeforeInitial`],
    /// [`ExternalError::SequenceOverflow`] and [`ExternalError::CommitConflict`]. Everything
    /// `O::apply` answers for the operation itself is inside the `Err`.
    pub async fn apply_committed(
        &self,
        commit: ExternalCommit<C>,
        operation: O,
    ) -> Result<ApplyOutcome<O::Output>, ExternalApplyError<O::Error>> {
        let (ack, rx) = oneshot::channel();
        let thunk = Box::new(move |conn: &mut Connection, state: &mut StoredState<C>| {
            let mut result = apply_operation::<C, O>(conn, state, commit, operation);
            let mut poison = reconcile_after_apply::<C, O>(conn, state, result.is_err())
                .err()
                .map(|err| err.to_string());
            if let Err(err) = conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>) {
                let message = format!("cannot clear the operation guard: {err}");
                poison = Some(
                    poison
                        .map(|prev| format!("{prev}; {message}"))
                        .unwrap_or(message),
                );
            }
            if let Some(message) = poison.as_ref() {
                result = Err(ExternalError::WriterPoisoned(message.clone()).into());
            }
            let _ = ack.send(result);
            poison.map(ExternalError::WriterPoisoned)
        });
        self.write_tx
            .send_async(WriterRequest::Apply(thunk))
            .await
            .map_err(|_| ExternalError::WriterClosed)?;
        rx.await.map_err(|_| ExternalError::WriterStopped)?
    }

    /// Durably advances over a committed non-SQLite entry.
    ///
    /// Callers must invoke either this method or [`Self::apply_committed`] for
    /// every global state-machine entry. This keeps snapshots aligned to the
    /// common applied frontier and makes omitted entries fail as sequence gaps.
    ///
    /// # Errors
    ///
    /// Everything [`Self::apply_committed`] answers, without the operation errors: this
    /// advances over a committed entry without executing anything.
    pub async fn advance_committed(
        &self,
        commit: ExternalCommit<C>,
    ) -> Result<ApplyOutcome<()>, ExternalError> {
        let (ack, rx) = oneshot::channel();
        let thunk = Box::new(move |conn: &mut Connection, state: &mut StoredState<C>| {
            let mut result = apply_advance(conn, state, commit);
            let poison = reconcile_after_apply::<C, O>(conn, state, result.is_err())
                .err()
                .map(|err| err.to_string());
            if let Some(message) = poison.as_ref() {
                result = Err(ExternalError::WriterPoisoned(message.clone()));
            }
            let _ = ack.send(result);
            poison.map(ExternalError::WriterPoisoned)
        });
        self.write_tx
            .send_async(WriterRequest::Apply(thunk))
            .await
            .map_err(|_| ExternalError::WriterClosed)?;
        rx.await.map_err(|_| ExternalError::WriterStopped)?
    }

    ///
    /// # Errors
    ///
    /// [`ExternalError::WriterClosed`] and [`ExternalError::WriterStopped`] when the writer no
    /// longer answers state.
    pub async fn last_applied(&self) -> Result<Option<ExternalApplied<C>>, ExternalError> {
        Ok(self.state().await?.last_applied)
    }

    /// Runs a typed read on one of the read pool's connections.
    ///
    /// Read connections use `SQLITE_OPEN_READ_ONLY`; toggling `query_only`
    /// cannot turn them into a write bypass.
    ///
    /// The read runs on that connection for as long as it runs: a closure that blocks parks it, and
    /// a parked connection is not available for the next read, nor for the shutdown and the restore
    /// that wait for every read connection of the node to be closed.
    ///
    /// The request goes into the pool's queue while the pool's lock is held, so a restore that
    /// starts after this read was accepted cannot slip its shutdowns in front of it.  A full queue
    /// is the one case where that ordering costs the lock: holding it across the queue wait would
    /// gate the restore's own write lock behind the reads it is trying to close, so a blocked
    /// request hands the lock back and takes the answer a closing pool gives.
    ///
    /// # Errors
    ///
    /// [`ExternalError::Pool`] while no read pool is available - after a snapshot restore it is
    /// the restore that serves reads -, [`ExternalError::ReadPanic`] for a read that panicked on its
    /// connection, and the [`ExternalError::Sqlite`] of the read itself.
    pub async fn read<T, F>(&self, read: F) -> Result<T, ExternalError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let on_fail = |fail| match fail {
            ActorFailure::Closed => ExternalError::Pool("the read pool is closed".into()),
            ActorFailure::Died => ExternalError::Pool("the read pool died during the read".into()),
            ActorFailure::Panicked(text) => ExternalError::ReadPanic(text),
        };
        let (req, queued) = Queued::build(
            Cow::from(EXTERNAL_READ_STATEMENT),
            0,
            move |conn, _size_hint, _sql| read(conn).map_err(ExternalError::from),
            on_fail,
        );

        {
            // The block is the guard's scope: the request is in the pool's queue before it ends.
            let read_actors = self.read_actors.read().await;
            let tx = read_actors
                .as_ref()
                .ok_or_else(|| {
                    ExternalError::Pool(
                        "read pool is unavailable after snapshot restore".to_string(),
                    )
                })?
                .clone();

            match tx.try_send(req) {
                Ok(()) => {}
                Err(flume::TrySendError::Full(req)) => {
                    drop(read_actors);
                    tx.send_async(req)
                        .await
                        .map_err(|_| on_fail(ActorFailure::Closed))?;
                }
                Err(flume::TrySendError::Disconnected(_)) => {
                    return Err(on_fail(ActorFailure::Closed));
                }
            }
        }

        queued.answer().await
    }

    /// Builds a complete SQLite snapshot behind the writer queue.
    ///
    /// SQLite Online Backup writes to a temporary name and atomically renames
    /// the completed artifact. A final UUID file is the crash-completion marker;
    /// the returned format/page-size/length/SHA-256 bind it to an outer manifest.
    /// Completed snapshot-file retention belongs to the caller.
    ///
    /// # Errors
    ///
    /// Everything [`Self::build_snapshot_into`] answers for the artifact it writes.
    pub async fn build_snapshot(&self) -> Result<ExternalSnapshot<C>, ExternalError> {
        let snapshot_id = Uuid::now_v7().to_string();
        let path = self.snapshots_dir.join(&snapshot_id);
        self.build_snapshot_at(snapshot_id, path).await
    }

    /// Builds a complete snapshot at a caller-owned final path.
    ///
    /// The destination must not exist and its parent must already exist. The
    /// final name is published without replacement only after the SQLite copy
    /// and staging file are durable. This lets an outer snapshot builder own
    /// staging and retention without granting it a raw database handle.
    ///
    /// # Errors
    ///
    /// [`ExternalError::SnapshotDestinationExists`] when the destination is already there,
    /// [`ExternalError::WriterClosed`] and [`ExternalError::WriterStopped`] when the writer
    /// does not answer, [`ExternalError::StaleSnapshot`] when the checkpoint to copy is older
    /// than the live one, and [`ExternalError::Io`] for the temporary file, the copy, the
    /// rename and their fsyncs.
    pub async fn build_snapshot_into(
        &self,
        path: impl Into<PathBuf>,
    ) -> Result<ExternalSnapshot<C>, ExternalError> {
        self.build_snapshot_at(Uuid::now_v7().to_string(), path.into())
            .await
    }

    /// Validates a caller-staged snapshot without opening or mutating a live
    /// external state machine.
    ///
    /// This proves the regular file, digest, SQLite integrity, embedded
    /// metadata, checkpoint, and retained receipt window match the supplied
    /// evidence. It does not prove compatibility with a particular live
    /// engine, activate the image, or authorize consensus-log reclamation.
    ///
    /// # Errors
    ///
    /// [`ExternalError::SnapshotMismatch`] for a file whose size, digest, embedded metadata,
    /// checkpoint or receipt window does not match its evidence, [`ExternalError::Sqlite`] for
    /// an image that does not pass the SQLite checks, [`ExternalError::Io`] for a file that
    /// cannot be read, and [`ExternalError::Join`] for the blocking validation task.
    pub async fn validate_snapshot(snapshot: &ExternalSnapshot<C>) -> Result<(), ExternalError> {
        let path = snapshot.path.clone();
        let evidence = snapshot.evidence.clone();
        task::spawn_blocking(move || validate_snapshot_file::<C, O>(&path, &evidence)).await??;
        Ok(())
    }

    async fn build_snapshot_at(
        &self,
        snapshot_id: String,
        path: PathBuf,
    ) -> Result<ExternalSnapshot<C>, ExternalError> {
        match fs::symlink_metadata(&path).await {
            Ok(_) => return Err(ExternalError::SnapshotDestinationExists(path)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let (ack, rx) = oneshot::channel();
        self.write_tx
            .send_async(WriterRequest::Snapshot {
                snapshot_id: snapshot_id.clone(),
                path: path.clone(),
                ack,
            })
            .await
            .map_err(|_| ExternalError::WriterClosed)?;
        let state = rx.await.map_err(|_| ExternalError::WriterStopped)??;
        let (sqlite_page_size, sqlite_bytes, sqlite_sha256) =
            inspect_snapshot(path.clone()).await?;
        let evidence =
            state.snapshot_evidence(snapshot_id, sqlite_page_size, sqlite_bytes, sqlite_sha256);
        Ok(ExternalSnapshot { evidence, path })
    }

    /// Validates and restores a caller-staged snapshot.
    ///
    /// Format, application identity, checkpoint, receipt window, file size,
    /// SHA-256, and SQLite `quick_check` are verified before the live database
    /// is touched. Older snapshots are rejected. Once the restore starts, it
    /// finishes even if the caller stops waiting.
    ///
    /// A restore that does not land leaves the node without a read pool. The live database is
    /// then the one from before the snapshot, and reads are not served from it.
    ///
    /// # Errors
    ///
    /// Everything [`Self::validate_snapshot`] answers for the staged image,
    /// [`ExternalError::Io`] for staging it into the snapshots directory,
    /// [`ExternalError::SnapshotMismatch`] for a snapshot id that is not a UUID,
    /// [`ExternalError::WriterClosed`] and [`ExternalError::WriterStopped`] when the writer
    /// does not run the restore, [`ExternalError::Pool`] for a read pool that cannot be rebuilt
    /// after it, and the restore errors of the writer itself.
    pub async fn install_snapshot(
        &self,
        snapshot: ExternalSnapshot<C>,
    ) -> Result<ExternalSnapshotEvidence<C>, ExternalError> {
        let parsed_id = Uuid::parse_str(&snapshot.evidence.snapshot_id)
            .map_err(|err| ExternalError::SnapshotMismatch(err.to_string()))?;
        let destination = self.snapshots_dir.join(parsed_id.to_string());
        let source = snapshot.path;
        let evidence = snapshot.evidence;
        let staged_evidence = evidence.clone();
        let staged = destination.clone();
        task::spawn_blocking(move || {
            let validate = |path: &Path| validate_snapshot_file::<C, O>(path, &staged_evidence);
            if source == staged {
                validate(&source)
            } else if staged.try_exists()? {
                validate(&source)?;
                validate(&staged)
            } else {
                stage_snapshot(&source, &staged, validate)
            }
        })
        .await??;

        let mut read_actors = self.read_actors.clone().write_owned().await;
        let read_config = self.read_config.clone();
        let write_tx = self.write_tx.clone();
        // Once read handles are closed, restore and reopen them even if the caller stops waiting.
        task::spawn(async move {
            close_read_actors(read_actors.take(), read_config.size).await;

            let (ack, rx) = oneshot::channel();
            write_tx
                .send_async(WriterRequest::Restore {
                    path: destination,
                    evidence: Box::new(evidence),
                    ack,
                })
                .await
                .map_err(|_| ExternalError::WriterClosed)?;
            let restore = rx.await.map_err(|_| ExternalError::WriterStopped)?;

            // The pool is rebuilt only over a database the restore really wrote. A restore that
            // never ran - a rejected image, a marker that would not write - leaves the live
            // database at the state it had before the snapshot, and a pool opened on it answers
            // reads from rows the node never agreed to. That is the damage a rejected snapshot
            // would leave behind, so the pool stays closed and every read says so.
            if restore.is_ok() {
                let (sender, _) = spawn_read_actors(
                    connect_read_conns_once(
                        &read_config.db_dir,
                        &read_config.filename,
                        read_config.prepared_statement_cache_capacity,
                        read_config.size,
                    )
                    .await
                    .map_err(|err| ExternalError::Pool(err.to_string()))?,
                    read_config.saturated_pool_threshold,
                    read_config.slow_query_threshold,
                    true,
                );
                *read_actors = Some(sender);
            }
            restore
        })
        .await?
    }

    /// Gracefully checkpoints/closes the writer, removes the dirty marker, and
    /// releases the advisory owner lock. The `owner.lock` inode is persistent.
    ///
    /// # Errors
    ///
    /// [`ExternalError::WriterClosed`] when the writer queue is already gone, and
    /// [`ExternalError::WriterStopped`] when it stops before acknowledging.
    pub async fn shutdown(self) -> Result<(), ExternalError> {
        let Self {
            write_tx,
            read_actors,
            read_config,
            snapshots_dir: _,
            _operation: _,
        } = self;
        let actors = read_actors.write().await.take();
        close_read_actors(actors, read_config.size).await;
        let (ack, rx) = oneshot::channel();
        write_tx
            .send_async(WriterRequest::Shutdown(ack))
            .await
            .map_err(|_| ExternalError::WriterClosed)?;
        rx.await.map_err(|_| ExternalError::WriterStopped)?
    }

    async fn state(&self) -> Result<StoredState<C>, ExternalError> {
        let (ack, rx) = oneshot::channel();
        self.write_tx
            .send_async(WriterRequest::State(ack))
            .await
            .map_err(|_| ExternalError::WriterClosed)?;
        rx.await.map_err(|_| ExternalError::WriterStopped)
    }

    #[cfg(test)]
    async fn synchronous_for_test(&self) -> Result<i64, ExternalError> {
        let (ack, rx) = oneshot::channel();
        self.write_tx
            .send_async(WriterRequest::Synchronous(ack))
            .await
            .map_err(|_| ExternalError::WriterClosed)?;
        rx.await.map_err(|_| ExternalError::WriterStopped)?
    }
}

impl<C> StoredState<C>
where
    C: Clone,
{
    fn snapshot_evidence(
        &self,
        snapshot_id: String,
        sqlite_page_size: u32,
        sqlite_bytes: u64,
        sqlite_sha256: Sha256Digest,
    ) -> ExternalSnapshotEvidence<C> {
        ExternalSnapshotEvidence {
            format_version: EXTERNAL_FORMAT_VERSION,
            snapshot_format: EXTERNAL_SQLITE_SNAPSHOT_FORMAT.to_string(),
            snapshot_id,
            application_id: self.application_id.clone(),
            initial_sequence: self.initial_sequence,
            initial_state_schema: self.initial_state_schema,
            receipt_codec: self.receipt_codec.clone(),
            checkpoint: self.last_applied.clone(),
            receipt_floor: self.receipt_floor,
            receipt_retention: self.receipt_retention as u64,
            max_receipt_bytes: self.max_receipt_bytes as u64,
            sqlite_page_size,
            sqlite_bytes,
            sqlite_sha256,
        }
    }
}

// The shutdown match below has arms with identical bodies on purpose: it picks the first error of
// (poisoned, durable, close) in that order, and each arm binds its error from a different tuple
// position, so the arms cannot be merged into one pattern.
#[allow(clippy::match_same_arms)]
fn spawn_external_writer<C, O>(
    mut conn: Connection,
    mut state: StoredState<C>,
    dirty_path: PathBuf,
    db_path: PathBuf,
    active_marker: &'static [u8],
    mut owner_guards: OpenGuards,
) -> flume::Sender<WriterRequest<C>>
where
    C: Clone + Debug + Eq + ExternalCodec + Send + 'static,
    O: DeterministicSqliteOperation,
{
    let (tx, rx) = flume::bounded(1);
    thread::spawn(move || {
        // The open future has no suspension point left at this handoff. Disarm here, inside the
        // thread that now owns both guards, so a failed spawn still runs the armed cleanup.
        owner_guards.disarm_init();
        let _ = ThreadPriority::Max.set_for_current();
        let mut shutdown_ack = None;
        let mut poisoned = None;
        while let Ok(request) = rx.recv() {
            match request {
                WriterRequest::Apply(apply) => {
                    if let Some(err) = apply(&mut conn, &mut state) {
                        let _ = write_dirty_marker(&dirty_path, DIRTY_POISONED);
                        poisoned = Some(err);
                        break;
                    }
                }
                WriterRequest::State(ack) => {
                    let _ = ack.send(state.clone());
                }
                WriterRequest::Snapshot {
                    snapshot_id,
                    path,
                    ack,
                } => {
                    let result = (|| {
                        persist_snapshot_id(&conn, &snapshot_id)?;
                        state.snapshot_id = Some(snapshot_id);
                        create_external_snapshot(&conn, &path)?;
                        Ok(state.clone())
                    })();
                    let _ = ack.send(result);
                }
                WriterRequest::Restore {
                    path,
                    evidence,
                    ack,
                } => {
                    let preflight = (|| {
                        validate_snapshot_compatibility(&state, &evidence)?;
                        reject_stale_snapshot(
                            state.last_applied.as_ref(),
                            evidence.checkpoint.as_ref(),
                        )?;
                        validate_snapshot_file::<C, O>(&path, &evidence)?;
                        Ok::<(), ExternalError>(())
                    })();
                    if let Err(err) = preflight {
                        let _ = ack.send(Err(err));
                        continue;
                    }
                    if let Err(err) = write_dirty_marker(&dirty_path, DIRTY_POISONED) {
                        let _ = ack.send(Err(err));
                        continue;
                    }

                    let result = (|| {
                        restore_snapshot(&mut conn, &path)?;
                        let restored = load_state::<C>(&conn)?;
                        validate_receipts::<C, O>(&conn, &restored)?;
                        let restored_evidence = restored.snapshot_evidence(
                            evidence.snapshot_id.clone(),
                            evidence.sqlite_page_size,
                            evidence.sqlite_bytes,
                            evidence.sqlite_sha256,
                        );
                        if restored_evidence != *evidence {
                            return Err(ExternalError::SnapshotMismatch(
                                "restored metadata differs from supplied evidence".to_string(),
                            ));
                        }
                        write_dirty_marker(&dirty_path, active_marker)?;
                        state = restored.clone();
                        Ok(restored_evidence)
                    })();
                    match result {
                        Ok(evidence) => {
                            let _ = ack.send(Ok(evidence));
                        }
                        Err(err) => {
                            let message = err.to_string();
                            let err = ExternalError::WriterPoisoned(format!(
                                "live snapshot restore failed: {message}"
                            ));
                            let _ = ack.send(Err(err));
                            poisoned = Some(ExternalError::WriterPoisoned(format!(
                                "live snapshot restore failed: {message}"
                            )));
                            break;
                        }
                    }
                }
                #[cfg(test)]
                WriterRequest::Synchronous(ack) => {
                    let result = conn
                        .pragma_query_value(None, "synchronous", |row| row.get(0))
                        .map_err(ExternalError::from);
                    let _ = ack.send(result);
                }
                WriterRequest::Shutdown(ack) => {
                    shutdown_ack = Some(ack);
                    break;
                }
            }
        }
        if let Err(err) = conn.execute("PRAGMA optimize", []) {
            warn!("Error optimizing external SQLite state machine: {err}");
        }
        let durable_result = if poisoned.is_none() {
            finalize_projection(&conn)
        } else {
            Ok(())
        };
        let close_result = conn.close().map_err(|(_, err)| ExternalError::Sqlite(err));
        let exit_result = match (poisoned, durable_result, close_result) {
            (Some(err), _, _) => Err(err),
            (None, Err(err), _) => Err(err),
            (None, Ok(()), Err(err)) => Err(err),
            (None, Ok(()), Ok(())) => sync_file_and_parent_blocking(&db_path)
                .and_then(|()| remove_dirty_marker(&dirty_path)),
        };
        drop(owner_guards);
        if let Some(ack) = shutdown_ack {
            let _ = ack.send(exit_result);
        }
    });
    tx
}

fn apply_operation<C, O>(
    conn: &mut Connection,
    state: &mut StoredState<C>,
    commit: ExternalCommit<C>,
    operation: O,
) -> Result<ApplyOutcome<O::Output>, ExternalApplyError<O::Error>>
where
    C: Clone + Debug + Eq + ExternalCodec,
    O: DeterministicSqliteOperation,
{
    match classify_commit(
        conn,
        state,
        &commit,
        ExternalEntryKind::Operation,
        O::RECEIPT_CODEC,
    )? {
        CommitClass::Retry(receipt) => {
            let output =
                O::decode_receipt(&receipt.receipt).map_err(ExternalError::Serialization)?;
            return Ok(ApplyOutcome::Recovered(output));
        }
        CommitClass::New => {}
    }

    conn.authorizer(Some(external_operation_authorizer))
        .map_err(ExternalError::from)?;
    let phase = InternalSqlitePhase::enter();
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(ExternalError::from)?;
    drop(phase);

    let output = operation
        .apply(&transaction)
        .map_err(ExternalApplyError::Operation)?;
    let receipt = O::encode_receipt(&output).map_err(ExternalError::Serialization)?;
    if receipt.len() > state.max_receipt_bytes {
        return Err(ExternalError::ReceiptTooLarge {
            actual: receipt.len(),
            maximum: state.max_receipt_bytes,
        }
        .into());
    }
    let receipt_digest = Sha256Digest::of(&receipt);
    let phase = InternalSqlitePhase::enter();
    let persisted = persist_new_commit(
        &transaction,
        state,
        &commit,
        ExternalEntryKind::Operation,
        O::RECEIPT_CODEC,
        &receipt,
        receipt_digest,
    )
    .and_then(|()| transaction.commit().map_err(ExternalError::from));
    drop(phase);
    persisted?;
    update_state_after_commit(state, commit, ExternalEntryKind::Operation, receipt_digest);
    Ok(ApplyOutcome::Applied(output))
}

fn reconcile_after_apply<C, O>(
    conn: &Connection,
    state: &mut StoredState<C>,
    apply_failed: bool,
) -> Result<(), ExternalError>
where
    C: Clone + Debug + Eq + ExternalCodec,
    O: DeterministicSqliteOperation,
{
    let _phase = InternalSqlitePhase::enter();
    if !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK")?;
    }
    if !conn.is_autocommit() {
        return Err(ExternalError::InvalidMetadata(
            "SQLite remained inside a transaction after apply".to_string(),
        ));
    }
    if apply_failed {
        let stored = load_state::<C>(conn)?;
        validate_receipts::<C, O>(conn, &stored)?;
        *state = stored;
    }
    Ok(())
}

/// Opens the `external_operation_authorizer` guard for Hiqlite's own
/// transaction control statements and `_hiqlite_external_*` bookkeeping.
///
/// Only ever held while no caller code runs.
struct InternalSqlitePhase;

impl InternalSqlitePhase {
    /// # Panics
    ///
    /// Panics in debug builds when phases are nested.
    fn enter() -> Self {
        let depth = INTERNAL_SQLITE_PHASE.with(|phase| {
            let depth = phase.get();
            phase.set(depth + 1);
            depth
        });
        debug_assert_eq!(depth, 0, "internal SQLite phases must never nest");
        Self
    }
}

impl Drop for InternalSqlitePhase {
    fn drop(&mut self) {
        INTERNAL_SQLITE_PHASE.with(|phase| phase.set(phase.get().saturating_sub(1)));
    }
}

fn external_operation_authorizer(context: AuthContext<'_>) -> Authorization {
    use Authorization::{Allow, Deny};

    if INTERNAL_SQLITE_PHASE.with(|phase| phase.get() > 0) {
        return Allow;
    }

    let protected = |name: &str| name.starts_with("_hiqlite_external_");
    match context.action {
        AuthAction::CreateIndex {
            index_name,
            table_name,
        }
        | AuthAction::DropIndex {
            index_name,
            table_name,
        }
        | AuthAction::CreateTrigger {
            trigger_name: index_name,
            table_name,
        }
        | AuthAction::DropTrigger {
            trigger_name: index_name,
            table_name,
        } if protected(index_name) || protected(table_name) => Deny,
        AuthAction::CreateTable { table_name }
        | AuthAction::DropTable { table_name }
        | AuthAction::CreateVtable { table_name, .. }
        | AuthAction::DropVtable { table_name, .. }
        | AuthAction::AlterTable { table_name, .. }
        | AuthAction::Analyze { table_name }
            if protected(table_name) =>
        {
            Deny
        }
        AuthAction::Insert { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::Update { table_name, .. }
            if protected(table_name) =>
        {
            Deny
        }
        AuthAction::Read { table_name, .. } if protected(table_name) => Deny,
        AuthAction::Reindex { index_name } if protected(index_name) => Deny,
        AuthAction::CreateTempIndex { .. }
        | AuthAction::CreateTempTable { .. }
        | AuthAction::CreateTempTrigger { .. }
        | AuthAction::CreateTempView { .. }
        | AuthAction::DropTempIndex { .. }
        | AuthAction::DropTempTable { .. }
        | AuthAction::DropTempTrigger { .. }
        | AuthAction::DropTempView { .. }
        | AuthAction::Pragma { .. }
        | AuthAction::Attach { .. }
        | AuthAction::Detach { .. }
        | AuthAction::Transaction { .. }
        | AuthAction::Savepoint { .. } => Deny,
        _ => Allow,
    }
}

fn apply_advance<C>(
    conn: &mut Connection,
    state: &mut StoredState<C>,
    commit: ExternalCommit<C>,
) -> Result<ApplyOutcome<()>, ExternalError>
where
    C: Clone + Debug + Eq + ExternalCodec,
{
    match classify_commit(
        conn,
        state,
        &commit,
        ExternalEntryKind::Advance,
        ADVANCE_RECEIPT_CODEC,
    )? {
        CommitClass::Retry(_) => return Ok(ApplyOutcome::Recovered(())),
        CommitClass::New => {}
    }

    let receipt = ().to_external_bytes();
    let receipt_digest = Sha256Digest::of(&receipt);
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    persist_new_commit(
        &transaction,
        state,
        &commit,
        ExternalEntryKind::Advance,
        ADVANCE_RECEIPT_CODEC,
        &receipt,
        receipt_digest,
    )?;
    transaction.commit()?;
    update_state_after_commit(state, commit, ExternalEntryKind::Advance, receipt_digest);
    Ok(ApplyOutcome::Applied(()))
}

enum CommitClass<C> {
    New,
    Retry(StoredReceipt<C>),
}

fn classify_commit<C>(
    conn: &Connection,
    state: &StoredState<C>,
    commit: &ExternalCommit<C>,
    kind: ExternalEntryKind,
    codec: &str,
) -> Result<CommitClass<C>, ExternalError>
where
    C: Clone + Debug + Eq + ExternalCodec,
{
    match &state.last_applied {
        None => match commit.sequence.cmp(&state.initial_sequence) {
            std::cmp::Ordering::Equal => Ok(CommitClass::New),
            std::cmp::Ordering::Greater => Err(ExternalError::SequenceGap {
                expected: state.initial_sequence,
                received: commit.sequence,
            }),
            std::cmp::Ordering::Less => Err(ExternalError::SequenceBeforeInitial {
                initial: state.initial_sequence,
                received: commit.sequence,
            }),
        },
        Some(current) if commit.sequence <= current.commit.sequence => {
            let receipt = load_receipt::<C>(conn, commit.sequence, state.max_receipt_bytes)?
                .ok_or(ExternalError::ReceiptUnavailable(commit.sequence))?;
            if receipt.commit != *commit || receipt.kind != kind || receipt.codec != codec {
                return Err(ExternalError::CommitConflict(commit.sequence));
            }
            Ok(CommitClass::Retry(receipt))
        }
        Some(current) => {
            let expected = current.commit.sequence.checked_next()?;
            if commit.sequence == expected {
                Ok(CommitClass::New)
            } else {
                Err(ExternalError::SequenceGap {
                    expected,
                    received: commit.sequence,
                })
            }
        }
    }
}

fn update_state_after_commit<C>(
    state: &mut StoredState<C>,
    commit: ExternalCommit<C>,
    kind: ExternalEntryKind,
    receipt_digest: Sha256Digest,
) {
    let floor_value = commit
        .sequence
        .0
        .saturating_sub(state.receipt_retention.saturating_sub(1) as u64)
        .max(state.initial_sequence.0);
    state.last_applied = Some(ExternalApplied {
        commit,
        kind,
        receipt_digest,
    });
    state.receipt_floor = Some(CommitSequence(floor_value));
}

fn persist_new_commit<C>(
    transaction: &Transaction<'_>,
    state: &StoredState<C>,
    commit: &ExternalCommit<C>,
    kind: ExternalEntryKind,
    codec: &str,
    receipt: &[u8],
    receipt_digest: Sha256Digest,
) -> Result<(), ExternalError>
where
    C: ExternalCodec,
{
    let coordinate = commit.coordinate.to_external_bytes();
    let floor = commit
        .sequence
        .0
        .saturating_sub(state.receipt_retention.saturating_sub(1) as u64)
        .max(state.initial_sequence.0);
    transaction.execute(
        &format!(
            "INSERT INTO {RECEIPTS_TABLE} \
             (sequence, coordinate, command_digest, kind, state_schema, receipt_schema, codec, receipt, receipt_digest) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
        ),
        params![
            encode_u64(commit.sequence.0),
            coordinate,
            commit.command_digest.0.as_slice(),
            kind.as_i64(),
            encode_u64(commit.state_schema),
            encode_u64(commit.receipt_schema),
            codec,
            receipt,
            receipt_digest.0.as_slice(),
        ],
    )?;
    transaction.execute(
        &format!(
            "UPDATE {METADATA_TABLE} SET \
             last_sequence=?1, last_coordinate=?2, last_command_digest=?3, last_kind=?4, \
             last_state_schema=?5, last_receipt_schema=?6, last_receipt_digest=?7, \
             receipt_floor=?8 WHERE singleton=1"
        ),
        params![
            encode_u64(commit.sequence.0),
            commit.coordinate.to_external_bytes(),
            commit.command_digest.0.as_slice(),
            kind.as_i64(),
            encode_u64(commit.state_schema),
            encode_u64(commit.receipt_schema),
            receipt_digest.0.as_slice(),
            encode_u64(floor),
        ],
    )?;
    transaction.execute(
        &format!("DELETE FROM {RECEIPTS_TABLE} WHERE sequence < ?1"),
        params![encode_u64(floor)],
    )?;
    Ok(())
}

fn create_metadata_tables(
    conn: &Connection,
    options: &ExternalSqliteOptions,
    receipt_codec: &str,
) -> Result<(), ExternalError> {
    conn.execute_batch(&format!(
        "CREATE TABLE {METADATA_TABLE} (\
             singleton INTEGER PRIMARY KEY CHECK(singleton=1),\
             format_version INTEGER NOT NULL,\
             application_id TEXT NOT NULL,\
             initial_sequence BLOB NOT NULL,\
             initial_state_schema BLOB NOT NULL,\
             receipt_codec TEXT NOT NULL,\
             receipt_retention BLOB NOT NULL,\
             max_receipt_bytes BLOB NOT NULL,\
             last_sequence BLOB,\
             last_coordinate BLOB,\
             last_command_digest BLOB,\
             last_kind INTEGER,\
             last_state_schema BLOB,\
             last_receipt_schema BLOB,\
             last_receipt_digest BLOB,\
             receipt_floor BLOB,\
             snapshot_id TEXT\
         );\
         CREATE TABLE {RECEIPTS_TABLE} (\
             sequence BLOB PRIMARY KEY,\
             coordinate BLOB NOT NULL,\
             command_digest BLOB NOT NULL,\
             kind INTEGER NOT NULL,\
             state_schema BLOB NOT NULL,\
             receipt_schema BLOB NOT NULL,\
             codec TEXT NOT NULL,\
             receipt BLOB NOT NULL,\
             receipt_digest BLOB NOT NULL\
         );"
    ))?;
    conn.execute(
        &format!(
            "INSERT INTO {METADATA_TABLE} \
             (singleton, format_version, application_id, initial_sequence, initial_state_schema, receipt_codec, receipt_retention, max_receipt_bytes) \
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)"
        ),
        params![
            i64::from(EXTERNAL_FORMAT_VERSION),
            options.application_id,
            encode_u64(options.initial_sequence.0),
            encode_u64(options.initial_state_schema),
            receipt_codec,
            encode_u64(options.receipt_retention as u64),
            encode_u64(options.max_receipt_bytes as u64),
        ],
    )?;
    Ok(())
}

fn require_metadata_table(conn: &Connection) -> Result<(), ExternalError> {
    if !metadata_table_exists(conn)? {
        return Err(ExternalError::MissingMetadata);
    }
    Ok(())
}

fn metadata_table_exists(conn: &Connection) -> Result<bool, ExternalError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            [METADATA_TABLE],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn load_state<C>(conn: &Connection) -> Result<StoredState<C>, ExternalError>
where
    C: Clone + Eq + ExternalCodec,
{
    type StateRow = (
        i64,
        String,
        Vec<u8>,
        Vec<u8>,
        String,
        Vec<u8>,
        Vec<u8>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<i64>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<String>,
    );

    require_metadata_table(conn)?;
    let row: StateRow = conn.query_row(
        &format!(
            "SELECT format_version, application_id, initial_sequence, initial_state_schema, \
             receipt_codec, receipt_retention, max_receipt_bytes, last_sequence, last_coordinate, \
             last_command_digest, last_kind, last_state_schema, last_receipt_schema, \
             last_receipt_digest, receipt_floor, snapshot_id \
             FROM {METADATA_TABLE} WHERE singleton=1"
        ),
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
                row.get(13)?,
                row.get(14)?,
                row.get(15)?,
            ))
        },
    )?;
    let format_version = u16::try_from(row.0)
        .map_err(|_| ExternalError::InvalidMetadata(format!("invalid format version {}", row.0)))?;
    if format_version != EXTERNAL_FORMAT_VERSION {
        return Err(ExternalError::UnsupportedFormat(format_version));
    }
    let initial_sequence = CommitSequence(decode_u64(&row.2, "initial_sequence")?);
    let initial_state_schema = decode_u64(&row.3, "initial_state_schema")?;
    let receipt_retention = usize::try_from(decode_u64(&row.5, "receipt_retention")?)
        .map_err(|_| ExternalError::InvalidMetadata("receipt_retention overflow".to_string()))?;
    let max_receipt_bytes = usize::try_from(decode_u64(&row.6, "max_receipt_bytes")?)
        .map_err(|_| ExternalError::InvalidMetadata("max_receipt_bytes overflow".to_string()))?;
    if !(1..=MAX_RECEIPT_RETENTION).contains(&receipt_retention) {
        return Err(ExternalError::InvalidMetadata(
            "receipt_retention is outside the supported range".to_string(),
        ));
    }
    if !(1..=MAX_RECEIPT_BYTES).contains(&max_receipt_bytes) {
        return Err(ExternalError::InvalidMetadata(
            "max_receipt_bytes is outside the supported range".to_string(),
        ));
    }

    let last_values_present = [
        row.7.is_some(),
        row.8.is_some(),
        row.9.is_some(),
        row.10.is_some(),
        row.11.is_some(),
        row.12.is_some(),
        row.13.is_some(),
        row.14.is_some(),
    ];
    if last_values_present.iter().any(|present| *present)
        && last_values_present.iter().any(|present| !*present)
    {
        return Err(ExternalError::InvalidMetadata(
            "partial last-applied metadata".to_string(),
        ));
    }
    let (last_applied, receipt_floor) = if last_values_present[0] {
        let sequence = CommitSequence(decode_u64(
            row.7.as_deref().expect("checked"),
            "last_sequence",
        )?);
        let coordinate = deserialize_exact(
            row.8.as_deref().expect("checked"),
            "last-applied coordinate",
        )?;
        let command_digest = decode_digest(row.9.as_deref().expect("checked"), "command_digest")?;
        let kind = ExternalEntryKind::from_i64(row.10.expect("checked"))?;
        let state_schema = decode_u64(row.11.as_deref().expect("checked"), "state_schema")?;
        let receipt_schema = decode_u64(row.12.as_deref().expect("checked"), "receipt_schema")?;
        let receipt_digest = decode_digest(row.13.as_deref().expect("checked"), "receipt_digest")?;
        let floor = CommitSequence(decode_u64(
            row.14.as_deref().expect("checked"),
            "receipt_floor",
        )?);
        (
            Some(ExternalApplied {
                commit: ExternalCommit {
                    sequence,
                    coordinate,
                    command_digest,
                    state_schema,
                    receipt_schema,
                },
                kind,
                receipt_digest,
            }),
            Some(floor),
        )
    } else {
        (None, None)
    };
    Ok(StoredState {
        application_id: row.1,
        initial_sequence,
        initial_state_schema,
        receipt_codec: row.4,
        receipt_retention,
        max_receipt_bytes,
        last_applied,
        receipt_floor,
        snapshot_id: row.15,
    })
}

fn load_receipt<C>(
    conn: &Connection,
    sequence: CommitSequence,
    max_receipt_bytes: usize,
) -> Result<Option<StoredReceipt<C>>, ExternalError>
where
    C: ExternalCodec,
{
    type ReceiptRow = (
        Vec<u8>,
        Vec<u8>,
        i64,
        Vec<u8>,
        Vec<u8>,
        String,
        Vec<u8>,
        Vec<u8>,
    );

    let encoded_size: Option<i64> = conn
        .query_row(
            &format!("SELECT length(receipt) FROM {RECEIPTS_TABLE} WHERE sequence=?1"),
            params![encode_u64(sequence.0)],
            |row| row.get(0),
        )
        .optional()?;
    let Some(encoded_size) = encoded_size else {
        return Ok(None);
    };
    let encoded_size = usize::try_from(encoded_size).map_err(|_| {
        ExternalError::InvalidMetadata(format!(
            "receipt at sequence {sequence} has an invalid size"
        ))
    })?;
    if encoded_size > max_receipt_bytes {
        return Err(ExternalError::InvalidMetadata(format!(
            "receipt at sequence {sequence} exceeds configured maximum"
        )));
    }

    let row: Option<ReceiptRow> = conn
        .query_row(
            &format!(
                "SELECT coordinate, command_digest, kind, state_schema, receipt_schema, codec, receipt, receipt_digest \
                 FROM {RECEIPTS_TABLE} WHERE sequence=?1"
            ),
            params![encode_u64(sequence.0)],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .optional()?;
    row.map(|row| {
        let coordinate = deserialize_exact(&row.0, "receipt coordinate")?;
        let receipt_digest = decode_digest(&row.7, "receipt_digest")?;
        if Sha256Digest::of(&row.6) != receipt_digest {
            return Err(ExternalError::InvalidMetadata(format!(
                "receipt digest mismatch at sequence {sequence}"
            )));
        }
        Ok(StoredReceipt {
            commit: ExternalCommit {
                sequence,
                coordinate,
                command_digest: decode_digest(&row.1, "command_digest")?,
                state_schema: decode_u64(&row.3, "state_schema")?,
                receipt_schema: decode_u64(&row.4, "receipt_schema")?,
            },
            kind: ExternalEntryKind::from_i64(row.2)?,
            codec: row.5,
            receipt: row.6,
            receipt_digest,
        })
    })
    .transpose()
}

fn validate_configuration<C>(
    state: &StoredState<C>,
    options: &ExternalSqliteOptions,
    receipt_codec: &str,
) -> Result<(), ExternalError> {
    let mut mismatches = Vec::new();
    if state.application_id != options.application_id {
        mismatches.push("application_id");
    }
    if state.initial_sequence != options.initial_sequence {
        mismatches.push("initial_sequence");
    }
    if state.initial_state_schema != options.initial_state_schema {
        mismatches.push("initial_state_schema");
    }
    if state.receipt_codec != receipt_codec {
        mismatches.push("receipt_codec");
    }
    if state.receipt_retention != options.receipt_retention {
        mismatches.push("receipt_retention");
    }
    if state.max_receipt_bytes != options.max_receipt_bytes {
        mismatches.push("max_receipt_bytes");
    }
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(ExternalError::ConfigurationMismatch(mismatches.join(", ")))
    }
}

fn validate_receipts<C, O>(conn: &Connection, state: &StoredState<C>) -> Result<(), ExternalError>
where
    C: Clone + Debug + Eq + ExternalCodec,
    O: DeterministicSqliteOperation,
{
    match (&state.last_applied, state.receipt_floor) {
        (None, None) => {
            let count: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM {RECEIPTS_TABLE}"),
                [],
                |row| row.get(0),
            )?;
            if count != 0 {
                return Err(ExternalError::InvalidMetadata(
                    "receipts exist without a checkpoint".to_string(),
                ));
            }
        }
        (Some(last), Some(floor)) => {
            if floor > last.commit.sequence {
                return Err(ExternalError::InvalidMetadata(
                    "receipt floor exceeds checkpoint".to_string(),
                ));
            }
            let expected_count = last.commit.sequence.0 - floor.0 + 1;
            if expected_count > state.receipt_retention as u64 {
                return Err(ExternalError::InvalidMetadata(
                    "receipt suffix exceeds configured retention".to_string(),
                ));
            }
            let expected_floor = last
                .commit
                .sequence
                .0
                .saturating_sub(state.receipt_retention.saturating_sub(1) as u64)
                .max(state.initial_sequence.0);
            if floor.0 != expected_floor {
                return Err(ExternalError::InvalidMetadata(
                    "receipt floor does not match configured retention".to_string(),
                ));
            }
            let mut statement = conn.prepare(&format!(
                "SELECT sequence FROM {RECEIPTS_TABLE} ORDER BY sequence"
            ))?;
            let sequences = statement
                .query_map([], |row| row.get::<_, Vec<u8>>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            if sequences.len() as u64 != expected_count {
                return Err(ExternalError::InvalidMetadata(
                    "receipt suffix count mismatch".to_string(),
                ));
            }
            for (offset, sequence) in sequences.iter().enumerate() {
                let actual = decode_u64(sequence, "receipt sequence")?;
                if actual != floor.0 + offset as u64 {
                    return Err(ExternalError::InvalidMetadata(
                        "receipt suffix contains a gap".to_string(),
                    ));
                }
                let receipt =
                    load_receipt::<C>(conn, CommitSequence(actual), state.max_receipt_bytes)?
                        .ok_or_else(|| {
                            ExternalError::InvalidMetadata(format!(
                                "receipt at sequence {actual} disappeared during validation"
                            ))
                        })?;
                let expected_codec = match receipt.kind {
                    ExternalEntryKind::Operation => state.receipt_codec.as_str(),
                    ExternalEntryKind::Advance => ADVANCE_RECEIPT_CODEC,
                };
                if receipt.codec != expected_codec {
                    return Err(ExternalError::InvalidMetadata(format!(
                        "receipt codec mismatch at sequence {actual}"
                    )));
                }
                if receipt.receipt.len() > state.max_receipt_bytes {
                    return Err(ExternalError::InvalidMetadata(format!(
                        "receipt at sequence {actual} exceeds configured maximum"
                    )));
                }
                match receipt.kind {
                    ExternalEntryKind::Operation => {
                        O::decode_receipt(&receipt.receipt).map_err(|err| {
                            ExternalError::InvalidMetadata(format!(
                                "operation receipt at sequence {actual} is not decodable: {err}"
                            ))
                        })?;
                    }
                    ExternalEntryKind::Advance => {
                        let canonical = ().to_external_bytes();
                        if receipt.receipt != canonical {
                            return Err(ExternalError::InvalidMetadata(format!(
                                "advance receipt at sequence {actual} is not canonical"
                            )));
                        }
                    }
                }
            }
            let newest = load_receipt::<C>(conn, last.commit.sequence, state.max_receipt_bytes)?
                .ok_or_else(|| {
                    ExternalError::InvalidMetadata("newest receipt is missing".to_string())
                })?;
            if newest.commit != last.commit
                || newest.kind != last.kind
                || newest.receipt_digest != last.receipt_digest
            {
                return Err(ExternalError::InvalidMetadata(
                    "newest receipt does not match checkpoint".to_string(),
                ));
            }
        }
        _ => {
            return Err(ExternalError::InvalidMetadata(
                "checkpoint and receipt floor presence mismatch".to_string(),
            ));
        }
    }
    Ok(())
}

fn persist_snapshot_id(conn: &Connection, snapshot_id: &str) -> Result<(), ExternalError> {
    conn.execute(
        &format!("UPDATE {METADATA_TABLE} SET snapshot_id=?1 WHERE singleton=1"),
        [snapshot_id],
    )?;
    Ok(())
}

fn validate_snapshot_file<C, O>(
    path: &Path,
    evidence: &ExternalSnapshotEvidence<C>,
) -> Result<(), ExternalError>
where
    C: Clone + Debug + Eq + ExternalCodec,
    O: DeterministicSqliteOperation,
{
    if evidence.format_version != EXTERNAL_FORMAT_VERSION {
        return Err(ExternalError::UnsupportedFormat(evidence.format_version));
    }
    if evidence.snapshot_format != EXTERNAL_SQLITE_SNAPSHOT_FORMAT {
        return Err(ExternalError::SnapshotMismatch(
            "unsupported SQLite snapshot format".to_string(),
        ));
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(ExternalError::SnapshotMismatch(
            "snapshot path is not a regular file".to_string(),
        ));
    }
    if metadata.len() != evidence.sqlite_bytes {
        return Err(ExternalError::SnapshotMismatch(
            "file size differs from evidence".to_string(),
        ));
    }
    let digest = hash_file_blocking(path)?;
    if digest != evidence.sqlite_sha256 {
        return Err(ExternalError::SnapshotMismatch(
            "file SHA-256 differs from evidence".to_string(),
        ));
    }
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(30))?;
    let quick_check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if quick_check != "ok" {
        return Err(ExternalError::SnapshotMismatch(format!(
            "SQLite quick_check returned {quick_check}"
        )));
    }
    let page_size: u32 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
    if page_size != evidence.sqlite_page_size {
        return Err(ExternalError::SnapshotMismatch(
            "SQLite page size differs from evidence".to_string(),
        ));
    }
    let state = load_state::<C>(&conn)?;
    validate_receipts::<C, O>(&conn, &state)?;
    if state.snapshot_id.as_deref() != Some(evidence.snapshot_id.as_str()) {
        return Err(ExternalError::SnapshotMismatch(
            "embedded snapshot ID differs from evidence".to_string(),
        ));
    }
    let actual = state.snapshot_evidence(
        evidence.snapshot_id.clone(),
        evidence.sqlite_page_size,
        evidence.sqlite_bytes,
        evidence.sqlite_sha256,
    );
    if actual != *evidence {
        return Err(ExternalError::SnapshotMismatch(
            "embedded metadata differs from evidence".to_string(),
        ));
    }
    Ok(())
}

fn validate_snapshot_compatibility<C>(
    live: &StoredState<C>,
    evidence: &ExternalSnapshotEvidence<C>,
) -> Result<(), ExternalError> {
    if evidence.format_version != EXTERNAL_FORMAT_VERSION {
        return Err(ExternalError::UnsupportedFormat(evidence.format_version));
    }
    if evidence.snapshot_format != EXTERNAL_SQLITE_SNAPSHOT_FORMAT {
        return Err(ExternalError::SnapshotMismatch(
            "unsupported SQLite snapshot format".to_string(),
        ));
    }
    let mut mismatches = Vec::new();
    if evidence.application_id != live.application_id {
        mismatches.push("application_id");
    }
    if evidence.initial_sequence != live.initial_sequence {
        mismatches.push("initial_sequence");
    }
    if evidence.initial_state_schema != live.initial_state_schema {
        mismatches.push("initial_state_schema");
    }
    if evidence.receipt_codec != live.receipt_codec {
        mismatches.push("receipt_codec");
    }
    if evidence.receipt_retention != live.receipt_retention as u64 {
        mismatches.push("receipt_retention");
    }
    if evidence.max_receipt_bytes != live.max_receipt_bytes as u64 {
        mismatches.push("max_receipt_bytes");
    }
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(ExternalError::SnapshotMismatch(format!(
            "incompatible {}",
            mismatches.join(", ")
        )))
    }
}

fn reject_stale_snapshot<C: Eq>(
    live: Option<&ExternalApplied<C>>,
    incoming: Option<&ExternalApplied<C>>,
) -> Result<(), ExternalError> {
    match (live, incoming) {
        (Some(_), None) => Err(ExternalError::StaleSnapshot),
        (Some(live), Some(incoming)) if incoming.commit.sequence < live.commit.sequence => {
            Err(ExternalError::StaleSnapshot)
        }
        (Some(live), Some(incoming))
            if incoming.commit.sequence == live.commit.sequence && incoming != live =>
        {
            Err(ExternalError::CommitConflict(incoming.commit.sequence))
        }
        _ => Ok(()),
    }
}

fn requires_projection_rebuild(error: &ExternalError) -> bool {
    matches!(
        error,
        ExternalError::MissingMetadata
            | ExternalError::InvalidMetadata(_)
            | ExternalError::UnsupportedFormat(_)
            | ExternalError::Serialization(_)
            | ExternalError::Sqlite(_)
    )
}

fn create_external_snapshot(conn: &Connection, path: &Path) -> Result<(), ExternalError> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push("~");
    let temporary = PathBuf::from(temporary);
    let _ = std::fs::remove_file(&temporary);
    if let Err(err) = conn.backup("main", &temporary, rusqlite::backup::NO_PROGRESS) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err.into());
    }
    if let Err(err) = sync_file_and_parent_blocking(&temporary) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    if let Err(err) = std::fs::hard_link(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return if err.kind() == std::io::ErrorKind::AlreadyExists {
            Err(ExternalError::SnapshotDestinationExists(path.to_owned()))
        } else {
            Err(err.into())
        };
    }
    sync_file_and_parent_blocking(path)?;
    std::fs::remove_file(&temporary)?;
    if let Some(parent) = temporary.parent() {
        sync_parent_directory(parent)?;
    }
    Ok(())
}

async fn inspect_snapshot(path: PathBuf) -> Result<(u32, u64, Sha256Digest), ExternalError> {
    task::spawn_blocking(move || {
        let bytes = std::fs::metadata(&path)?.len();
        let digest = hash_file_blocking(&path)?;
        let conn = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let page_size: u32 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
        Ok((page_size, bytes, digest))
    })
    .await?
}

fn hash_file_blocking(path: &Path) -> Result<Sha256Digest, ExternalError> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(Sha256Digest(hasher.finalize().into()))
}

fn stage_snapshot(
    source: &Path,
    destination: &Path,
    validate: impl Fn(&Path) -> Result<(), ExternalError>,
) -> Result<(), ExternalError> {
    if !source.metadata()?.is_file() {
        return Err(ExternalError::SnapshotMismatch(
            "snapshot source must be a regular file".into(),
        ));
    }
    let staging = destination.with_extension(format!("{}.incoming", Uuid::now_v7()));
    let mut source = File::open(source)?;
    let mut staged = File::create_new(&staging)?;
    let result = (|| {
        std::io::copy(&mut source, &mut staged)?;
        staged.sync_all()?;
        drop(staged);
        validate(&staging)?;
        match std::fs::hard_link(&staging, destination) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => validate(destination),
            Err(err) => Err(err.into()),
        }
    })();
    let _ = std::fs::remove_file(&staging);
    result?;
    if let Some(parent) = destination.parent() {
        sync_parent_directory(parent)?;
    }
    Ok(())
}

/// Blocking counterpart used by the guard-owning open phase. It removes every SQLite sidecar
/// before a projection is explicitly rebuilt.
fn remove_projection_files_blocking(db_dir: &Path, filename: &str) -> Result<(), ExternalError> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = db_dir.join(format!("{filename}{suffix}"));
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    sync_parent_directory(db_dir)?;
    Ok(())
}

fn remove_dirty_marker(path: &Path) -> Result<(), ExternalError> {
    std::fs::remove_file(path)?;
    if let Some(parent) = path.parent() {
        sync_parent_directory(parent)?;
    }
    Ok(())
}

fn write_dirty_marker(path: &Path, state: &[u8]) -> Result<(), ExternalError> {
    use std::io::Write;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(state)?;
    file.sync_all()?;
    if let Some(parent) = path.parent() {
        sync_parent_directory(parent)?;
    }
    Ok(())
}

fn finalize_projection(conn: &Connection) -> Result<(), ExternalError> {
    conn.pragma_update(None, "synchronous", "FULL")?;
    let (busy, _, _): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if busy != 0 {
        return Err(ExternalError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("final WAL checkpoint remained busy".to_string()),
        )));
    }
    Ok(())
}

fn sync_parent_directory(path: &Path) -> Result<(), ExternalError> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn sync_file_blocking(path: &Path) -> Result<(), ExternalError> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(path)?
        .sync_all()?;
    Ok(())
}

fn sync_file_and_parent_blocking(path: &Path) -> Result<(), ExternalError> {
    sync_file_blocking(path)?;
    if let Some(parent) = path.parent() {
        sync_parent_directory(parent)?;
    }
    Ok(())
}

fn encode_u64(value: u64) -> Vec<u8> {
    value.to_be_bytes().to_vec()
}

fn decode_u64(bytes: &[u8], field: &str) -> Result<u64, ExternalError> {
    let bytes: [u8; 8] = bytes.try_into().map_err(|_| {
        ExternalError::InvalidMetadata(format!("{field} must contain exactly 8 bytes"))
    })?;
    Ok(u64::from_be_bytes(bytes))
}

fn decode_digest(bytes: &[u8], field: &str) -> Result<Sha256Digest, ExternalError> {
    let bytes: [u8; 32] = bytes.try_into().map_err(|_| {
        ExternalError::InvalidMetadata(format!("{field} must contain exactly 32 bytes"))
    })?;
    Ok(Sha256Digest(bytes))
}

fn deserialize_exact<T: ExternalCodec>(mut bytes: &[u8], field: &str) -> Result<T, ExternalError> {
    let value = T::decode_from(&mut bytes).map_err(ExternalError::Serialization)?;
    if !bytes.is_empty() {
        return Err(ExternalError::InvalidMetadata(format!(
            "{field} contains trailing bytes"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(1);

    #[derive(Debug)]
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../.tmp")
                .join(format!(
                    "hiqlite-external-{name}-{}-{id}",
                    std::process::id()
                ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
    struct Coordinate {
        term: u64,
        node: u64,
        index: u64,
    }

    crate::external_codec!(Coordinate { term, node, index });

    #[derive(Debug)]
    enum TestOperation {
        Create,
        CreateImplicit,
        Insert { id: i64, value: &'static str },
        InsertImplicit { value: &'static str },
        DeleteImplicit { rowid: i64 },
        InsertThenFail { id: i64 },
        Reject(&'static str),
        TamperMetadata,
    }

    #[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
    enum TestReceipt {
        Created,
        Inserted(i64),
        Deleted(i64),
        Rejected(String),
    }

    // Hand-written enum codec using the legacy bincode layout (u32 variant tag).
    impl ExternalCodec for TestReceipt {
        fn encode_into(&self, out: &mut Vec<u8>) {
            match self {
                Self::Created => 0u32.encode_into(out),
                Self::Inserted(id) => (1u32, *id).encode_into(out),
                Self::Deleted(id) => (2u32, *id).encode_into(out),
                Self::Rejected(reason) => {
                    3u32.encode_into(out);
                    reason.encode_into(out);
                }
            }
        }

        fn decode_from(input: &mut &[u8]) -> Result<Self, String> {
            Ok(match u32::decode_from(input)? {
                0 => Self::Created,
                1 => Self::Inserted(i64::decode_from(input)?),
                2 => Self::Deleted(i64::decode_from(input)?),
                3 => Self::Rejected(String::decode_from(input)?),
                tag => return Err(format!("unknown test receipt tag {tag}")),
            })
        }
    }

    #[derive(Debug, Clone, Eq, PartialEq)]
    enum TestOperationError {
        Forced,
        Sqlite(String),
    }

    impl Display for TestOperationError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Forced => write!(f, "forced operation failure"),
                Self::Sqlite(err) => write!(f, "SQLite operation failure: {err}"),
            }
        }
    }

    impl DeterministicSqliteOperation for TestOperation {
        type Output = TestReceipt;
        type Error = TestOperationError;

        const RECEIPT_CODEC: &'static str = "hiqlite-test-receipt-v1";

        fn apply(self, transaction: &Transaction<'_>) -> Result<Self::Output, Self::Error> {
            match self {
                Self::Create => {
                    transaction
                        .execute(
                            "CREATE TABLE items (id INTEGER PRIMARY KEY, value TEXT NOT NULL)",
                            [],
                        )
                        .unwrap();
                    Ok(TestReceipt::Created)
                }
                Self::CreateImplicit => {
                    transaction
                        .execute("CREATE TABLE implicit_ids (value TEXT NOT NULL)", [])
                        .map_err(|err| TestOperationError::Sqlite(err.to_string()))?;
                    Ok(TestReceipt::Created)
                }
                Self::Insert { id, value } => {
                    transaction
                        .execute(
                            "INSERT INTO items (id, value) VALUES (?1, ?2)",
                            params![id, value],
                        )
                        .unwrap();
                    Ok(TestReceipt::Inserted(id))
                }
                Self::InsertImplicit { value } => {
                    transaction
                        .execute("INSERT INTO implicit_ids (value) VALUES (?1)", [value])
                        .map_err(|err| TestOperationError::Sqlite(err.to_string()))?;
                    Ok(TestReceipt::Inserted(transaction.last_insert_rowid()))
                }
                Self::DeleteImplicit { rowid } => {
                    transaction
                        .execute("DELETE FROM implicit_ids WHERE rowid=?1", [rowid])
                        .map_err(|err| TestOperationError::Sqlite(err.to_string()))?;
                    Ok(TestReceipt::Deleted(rowid))
                }
                Self::InsertThenFail { id } => {
                    transaction
                        .execute(
                            "INSERT INTO items (id, value) VALUES (?1, 'rolled-back')",
                            [id],
                        )
                        .unwrap();
                    Err(TestOperationError::Forced)
                }
                Self::Reject(reason) => Ok(TestReceipt::Rejected(reason.to_string())),
                Self::TamperMetadata => transaction
                    .execute("DELETE FROM _hiqlite_external_state", [])
                    .map(|_| TestReceipt::Created)
                    .map_err(|err| TestOperationError::Sqlite(err.to_string())),
            }
        }

        fn encode_receipt(output: &Self::Output) -> Result<Vec<u8>, String> {
            let mut bytes = b"test-receipt-v1\0".to_vec();
            output.encode_into(&mut bytes);
            Ok(bytes)
        }

        fn decode_receipt(bytes: &[u8]) -> Result<Self::Output, String> {
            let bytes = bytes
                .strip_prefix(b"test-receipt-v1\0")
                .ok_or_else(|| "invalid test receipt prefix".to_string())?;
            deserialize_exact(bytes, "test receipt").map_err(|err| err.to_string())
        }
    }

    type TestEngine = ExternalSqlite<Coordinate, TestOperation>;

    fn options(dir: &TestDir) -> ExternalSqliteOptions {
        let mut options = ExternalSqliteOptions::new(&dir.0, "workspace-test-v1");
        options.read_pool_size = 2;
        options.receipt_retention = 2;
        options
    }

    fn commit(sequence: u64, command: &str) -> ExternalCommit<Coordinate> {
        ExternalCommit {
            sequence: CommitSequence(sequence),
            coordinate: Coordinate {
                term: 7,
                node: 3,
                index: sequence + 100,
            },
            command_digest: Sha256Digest::of(command),
            state_schema: 1,
            receipt_schema: 1,
        }
    }

    async fn count_items(engine: &TestEngine) -> i64 {
        engine
            .read(|conn| conn.query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn dense_frontier_exact_retries_conflicts_and_rollback() {
        let dir = TestDir::new("frontier");
        let options = options(&dir);
        let engine = TestEngine::open(options.clone()).await.unwrap();

        let err = engine
            .apply_committed(commit(0, "before-initial"), TestOperation::Create)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ExternalApplyError::Engine(ExternalError::SequenceBeforeInitial { .. })
        ));

        assert_eq!(
            engine
                .apply_committed(commit(1, "create-v1"), TestOperation::Create)
                .await
                .unwrap(),
            ApplyOutcome::Applied(TestReceipt::Created)
        );
        assert_eq!(
            engine
                .advance_committed(commit(2, "global-membership-entry"))
                .await
                .unwrap(),
            ApplyOutcome::Applied(())
        );
        let insert = commit(3, "insert-1-v1");
        assert_eq!(
            engine
                .apply_committed(
                    insert.clone(),
                    TestOperation::Insert {
                        id: 1,
                        value: "one",
                    },
                )
                .await
                .unwrap(),
            ApplyOutcome::Applied(TestReceipt::Inserted(1))
        );

        // The exact retry returns the stored receipt and never executes the supplied value.
        assert_eq!(
            engine
                .apply_committed(insert.clone(), TestOperation::InsertThenFail { id: 99 })
                .await
                .unwrap(),
            ApplyOutcome::Recovered(TestReceipt::Inserted(1))
        );
        assert_eq!(count_items(&engine).await, 1);

        let mut conflicting = insert.clone();
        conflicting.command_digest = Sha256Digest::of("different-canonical-command");
        let err = engine
            .apply_committed(conflicting, TestOperation::Reject("unused"))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ExternalApplyError::Engine(ExternalError::CommitConflict(CommitSequence(3)))
        ));
        assert!(matches!(
            engine.advance_committed(insert.clone()).await.unwrap_err(),
            ExternalError::CommitConflict(CommitSequence(3))
        ));

        let err = engine
            .apply_committed(
                commit(5, "gap"),
                TestOperation::Insert {
                    id: 5,
                    value: "gap",
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ExternalApplyError::Engine(ExternalError::SequenceGap {
                expected: CommitSequence(4),
                received: CommitSequence(5)
            })
        ));

        let rejected = commit(4, "deterministic-rejection-v1");
        let err = engine
            .apply_committed(rejected.clone(), TestOperation::InsertThenFail { id: 4 })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ExternalApplyError::Operation(TestOperationError::Forced)
        ));
        assert_eq!(
            engine
                .last_applied()
                .await
                .unwrap()
                .unwrap()
                .commit
                .sequence,
            CommitSequence(3)
        );
        assert_eq!(count_items(&engine).await, 1);

        assert_eq!(
            engine
                .apply_committed(rejected.clone(), TestOperation::Reject("denied"))
                .await
                .unwrap(),
            ApplyOutcome::Applied(TestReceipt::Rejected("denied".to_string()))
        );
        assert_eq!(
            engine
                .apply_committed(rejected.clone(), TestOperation::InsertThenFail { id: 44 })
                .await
                .unwrap(),
            ApplyOutcome::Recovered(TestReceipt::Rejected("denied".to_string()))
        );

        // Retention=2 now covers [3, 4], so the explicit advance at 2 is unavailable.
        assert!(matches!(
            engine
                .advance_committed(commit(2, "global-membership-entry"))
                .await
                .unwrap_err(),
            ExternalError::ReceiptUnavailable(CommitSequence(2))
        ));

        engine.shutdown().await.unwrap();
        let reopened = TestEngine::open(options).await.unwrap();
        assert_eq!(
            reopened
                .apply_committed(rejected, TestOperation::InsertThenFail { id: 45 })
                .await
                .unwrap(),
            ApplyOutcome::Recovered(TestReceipt::Rejected("denied".to_string()))
        );
        assert_eq!(count_items(&reopened).await, 1);
        reopened.shutdown().await.unwrap();
    }

    #[test]
    fn staging_does_not_replace_an_existing_snapshot() {
        let directory = TestDir::new("staging-collision");
        let source = directory.0.join("source");
        let destination = directory.0.join("snapshot");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&destination, b"existing").unwrap();
        let result = stage_snapshot(&source, &destination, |path| {
            if std::fs::read(path)? == b"new" {
                Ok(())
            } else {
                Err(ExternalError::SnapshotMismatch("different bytes".into()))
            }
        });
        assert!(matches!(result, Err(ExternalError::SnapshotMismatch(_))));
        assert_eq!(std::fs::read(&destination).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn snapshot_evidence_restore_receipts_and_staleness() {
        let source_dir = TestDir::new("snapshot-source");
        let source_options = options(&source_dir);
        let source = TestEngine::open(source_options).await.unwrap();
        source
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        let insert = commit(2, "insert-1-v1");
        source
            .apply_committed(
                insert.clone(),
                TestOperation::Insert {
                    id: 1,
                    value: "one",
                },
            )
            .await
            .unwrap();
        let snapshot = source.build_snapshot().await.unwrap();
        assert_eq!(snapshot.evidence.format_version, EXTERNAL_FORMAT_VERSION);
        assert_eq!(snapshot.evidence.application_id, "workspace-test-v1");
        assert_eq!(
            snapshot.evidence.receipt_codec,
            TestOperation::RECEIPT_CODEC
        );
        assert_eq!(
            snapshot
                .evidence
                .checkpoint
                .as_ref()
                .unwrap()
                .commit
                .sequence,
            CommitSequence(2)
        );
        assert!(snapshot.evidence.sqlite_bytes > 0);
        TestEngine::validate_snapshot(&snapshot).await.unwrap();
        let caller_path = source_dir.0.join("caller-owned.snapshot");
        let caller_snapshot = source.build_snapshot_into(&caller_path).await.unwrap();
        assert_eq!(caller_snapshot.path, caller_path);
        assert!(matches!(
            source.build_snapshot_into(&caller_path).await.unwrap_err(),
            ExternalError::SnapshotDestinationExists(path) if path == caller_path
        ));
        source.shutdown().await.unwrap();

        let corrupt_path = source_dir.0.join("corrupt-receipt-window.sqlite");
        std::fs::copy(&snapshot.path, &corrupt_path).unwrap();
        let corrupt_conn = Connection::open(&corrupt_path).unwrap();
        corrupt_conn
            .execute(
                &format!(
                    "DELETE FROM {RECEIPTS_TABLE} WHERE sequence=(SELECT MIN(sequence) FROM {RECEIPTS_TABLE})"
                ),
                [],
            )
            .unwrap();
        drop(corrupt_conn);
        let (page_size, bytes, digest) = inspect_snapshot(corrupt_path.clone()).await.unwrap();
        let mut corrupt_receipts = snapshot.clone();
        corrupt_receipts.path = corrupt_path;
        corrupt_receipts.evidence.sqlite_page_size = page_size;
        corrupt_receipts.evidence.sqlite_bytes = bytes;
        corrupt_receipts.evidence.sqlite_sha256 = digest;

        let target_dir = TestDir::new("snapshot-target");
        let target_options = options(&target_dir);
        let target = TestEngine::open(target_options).await.unwrap();

        assert!(matches!(
            target.install_snapshot(corrupt_receipts).await.unwrap_err(),
            ExternalError::InvalidMetadata(_)
        ));

        let mut wrong_format = snapshot.clone();
        wrong_format.evidence.format_version += 1;
        assert!(matches!(
            target.install_snapshot(wrong_format).await.unwrap_err(),
            ExternalError::UnsupportedFormat(_)
        ));
        let mut wrong_application = snapshot.clone();
        wrong_application.evidence.application_id = "another-app".to_string();
        assert!(matches!(
            target
                .install_snapshot(wrong_application)
                .await
                .unwrap_err(),
            ExternalError::SnapshotMismatch(_)
        ));
        let mut wrong_hash = snapshot.clone();
        wrong_hash.evidence.sqlite_sha256 = Sha256Digest::of("wrong");
        assert!(matches!(
            target.install_snapshot(wrong_hash).await.unwrap_err(),
            ExternalError::SnapshotMismatch(_)
        ));

        let mut permissions = std::fs::metadata(&snapshot.path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&snapshot.path, permissions).unwrap();
        assert_eq!(
            target.install_snapshot(snapshot.clone()).await.unwrap(),
            snapshot.evidence.clone()
        );
        #[cfg(windows)]
        {
            let mut permissions = std::fs::metadata(&snapshot.path).unwrap().permissions();
            permissions.set_readonly(false);
            std::fs::set_permissions(&snapshot.path, permissions).unwrap();
        }
        assert_eq!(count_items(&target).await, 1);
        assert_eq!(
            target
                .apply_committed(insert, TestOperation::InsertThenFail { id: 99 })
                .await
                .unwrap(),
            ApplyOutcome::Recovered(TestReceipt::Inserted(1))
        );
        target
            .apply_committed(
                commit(3, "insert-2-v1"),
                TestOperation::Insert {
                    id: 2,
                    value: "two",
                },
            )
            .await
            .unwrap();
        assert_eq!(count_items(&target).await, 2);
        assert!(matches!(
            target.install_snapshot(snapshot).await.unwrap_err(),
            ExternalError::StaleSnapshot
        ));
        target.shutdown().await.unwrap();
    }

    /// A restore the writer rejects happens after the read pool is already closed. The live
    /// database is then the one from before the snapshot, so the pool must not be rebuilt over
    /// it: reads served from that database answer with rows the node never agreed to restore.
    #[tokio::test]
    async fn a_rejected_restore_leaves_no_read_pool_over_the_pre_restore_database() {
        let source_dir = TestDir::new("rejected-restore-source");
        let source = TestEngine::open(options(&source_dir)).await.unwrap();
        source
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        source
            .apply_committed(
                commit(2, "insert-v1"),
                TestOperation::Insert {
                    id: 1,
                    value: "snapshot",
                },
            )
            .await
            .unwrap();
        let snapshot = source.build_snapshot().await.unwrap();
        source.shutdown().await.unwrap();

        // The target has its own `items` table with its own rows, which is exactly what a pool
        // left over the pre-restore database would hand back as the restored state.
        let target_dir = TestDir::new("rejected-restore-target");
        let target = TestEngine::open(options(&target_dir)).await.unwrap();
        target
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        target
            .apply_committed(
                commit(2, "insert-v1"),
                TestOperation::Insert {
                    id: 7,
                    value: "local",
                },
            )
            .await
            .unwrap();
        assert_eq!(count_items(&target).await, 1);

        // The target moves past the snapshot, so the writer rejects it in its own preflight,
        // which is the point where the read pool is closed already.
        target
            .apply_committed(
                commit(3, "insert-2-v1"),
                TestOperation::Insert {
                    id: 8,
                    value: "local-2",
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            target.install_snapshot(snapshot).await.unwrap_err(),
            ExternalError::StaleSnapshot
        ));

        let err = target
            .read(|conn| {
                conn.query_row("SELECT COUNT(*) FROM items", [], |row| row.get::<_, i64>(0))
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, ExternalError::Pool(_)),
            "a rejected restore left a read pool over the pre-restore database: {err}"
        );

        target.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn adoption_is_explicit_and_preserves_existing_application_state() {
        let dir = TestDir::new("adopt-existing");
        let options = options(&dir);
        let db_dir = dir.0.join("external_state_machine/db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("external.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE adopted (id INTEGER PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO adopted(id, value) VALUES (1, 'kept');",
        )
        .unwrap();
        drop(conn);

        let engine = TestEngine::adopt_existing_projection(options.clone())
            .await
            .unwrap();
        assert_eq!(
            engine
                .read(|conn| {
                    conn.query_row("SELECT value FROM adopted WHERE id=1", [], |row| {
                        row.get::<_, String>(0)
                    })
                })
                .await
                .unwrap(),
            "kept"
        );
        assert!(engine.last_applied().await.unwrap().is_none());
        engine.shutdown().await.unwrap();

        assert!(matches!(
            TestEngine::adopt_existing_projection(options.clone())
                .await
                .err()
                .unwrap(),
            ExternalError::AdoptionNotAllowed(_)
        ));
        TestEngine::open(options)
            .await
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_restore_replaces_the_pool_even_if_the_caller_stops_waiting() {
        let source_dir = TestDir::new("restore-read-source");
        let source = TestEngine::open(options(&source_dir)).await.unwrap();
        source
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        source
            .apply_committed(
                commit(2, "insert-v1"),
                TestOperation::Insert {
                    id: 1,
                    value: "restored",
                },
            )
            .await
            .unwrap();
        let snapshot = source.build_snapshot().await.unwrap();
        source.shutdown().await.unwrap();

        let target_dir = TestDir::new("restore-read-target");
        let target = std::sync::Arc::new(TestEngine::open(options(&target_dir)).await.unwrap());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let reader = std::sync::Arc::clone(&target);
        let read = tokio::spawn(async move {
            reader
                .read(move |conn| {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                })
                .await
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("read closure should start");

        let installer = std::sync::Arc::clone(&target);
        let install = tokio::spawn(async move { installer.install_snapshot(snapshot).await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while target.read_actors.try_read().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restore should take the pool lock");
        install.abort();
        assert!(install.await.unwrap_err().is_cancelled());
        release_tx.send(()).unwrap();
        assert_eq!(read.await.unwrap().unwrap(), 1);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), count_items(&target))
                .await
                .unwrap(),
            1
        );

        std::sync::Arc::try_unwrap(target)
            .ok()
            .expect("all test handles should be dropped")
            .shutdown()
            .await
            .unwrap();
    }

    /// The saturation guard: a read pool whose queue is full of queued reads has no slot left for a
    /// shutdown, and the connections that took the parked reads are not coming back to take one.
    /// Closing the pool must then fall back to the disconnect and the restore must still complete,
    /// instead of sitting behind reads that only a free connection can answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn snapshot_restore_completes_over_a_saturated_read_pool() {
        let source_dir = TestDir::new("saturated-source");
        let source = TestEngine::open(options(&source_dir)).await.unwrap();
        source
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        source
            .apply_committed(
                commit(2, "insert-v1"),
                TestOperation::Insert {
                    id: 1,
                    value: "restored",
                },
            )
            .await
            .unwrap();
        let snapshot = source.build_snapshot().await.unwrap();
        source.shutdown().await.unwrap();

        let target_dir = TestDir::new("saturated-target");
        let target = std::sync::Arc::new(TestEngine::open(options(&target_dir)).await.unwrap());

        // The pool of this fixture is 2 connections with a queue of 8: 2 parked reads take both
        // connections and 8 queued reads fill the queue, so no shutdown can be queued at all.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = flume::bounded::<()>(2);
        let mut parked = Vec::new();
        for _ in 0..2 {
            let engine = std::sync::Arc::clone(&target);
            let started_tx = started_tx.clone();
            let release_rx = release_rx.clone();
            parked.push(tokio::spawn(async move {
                engine
                    .read(move |conn| {
                        started_tx.send(()).unwrap();
                        let _ = release_rx.recv();
                        conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                    })
                    .await
            }));
        }
        drop(release_rx);
        for _ in 0..2 {
            started_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("both parked reads should start");
        }
        drop(started_tx);

        let mut queued = Vec::new();
        for _ in 0..8 {
            let engine = std::sync::Arc::clone(&target);
            queued.push(tokio::spawn(async move {
                engine
                    .read(|conn| conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0)))
                    .await
            }));
        }
        time::sleep(Duration::from_millis(250)).await;

        let installer = std::sync::Arc::clone(&target);
        let restore = tokio::time::timeout(
            Duration::from_secs(20),
            installer.install_snapshot(snapshot),
        )
        .await
        .unwrap_or_else(|_| panic!("the restore never completed over a saturated read pool"));
        restore.expect("the restore must succeed");

        // Every read of the closed set has to hand back its own answer before the engine can be
        // dropped.  The parked reads are released first: a queued sender keeps the closed set
        // connected, so its own reads only drain once a connection is free again.
        drop(installer);
        let release = release_tx.clone();
        drop(release_tx);
        release.send(()).unwrap();
        release.send(()).unwrap();
        drop(release);
        for read in parked {
            let _ = read.await;
        }
        for read in queued {
            let _ = read.await;
        }

        assert_eq!(
            count_items(&target).await,
            1,
            "the restored rows are what reads see"
        );

        std::sync::Arc::try_unwrap(target)
            .ok()
            .expect("all test handles should be dropped")
            .shutdown()
            .await
            .unwrap();
    }

    /// The lock guard: a read that is blocked on a full queue must not sit on the pool's lock,
    /// because the restore takes that same lock, and a queue wait held on it gates the restore
    /// behind the very reads it is trying to close.
    ///
    /// The fixture's pool is 2 connections with a queue of 8, so 2 parked reads plus 9 more leave
    /// exactly one sender with no slot - the shape that blocks a send.  The restore has to complete
    /// while that read is still blocked and the parked reads are still parked: releasing them first
    /// would let a gated restore finish for the wrong reason.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_blocked_on_a_full_queue_does_not_gate_the_restore() {
        let source_dir = TestDir::new("gated-source");
        let source = TestEngine::open(options(&source_dir)).await.unwrap();
        source
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        source
            .apply_committed(
                commit(2, "insert-v1"),
                TestOperation::Insert {
                    id: 1,
                    value: "restored",
                },
            )
            .await
            .unwrap();
        let snapshot = source.build_snapshot().await.unwrap();
        source.shutdown().await.unwrap();

        let target_dir = TestDir::new("gated-target");
        let target = std::sync::Arc::new(TestEngine::open(options(&target_dir)).await.unwrap());

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = flume::bounded::<()>(2);
        let mut parked = Vec::new();
        for _ in 0..2 {
            let engine = std::sync::Arc::clone(&target);
            let started_tx = started_tx.clone();
            let release_rx = release_rx.clone();
            parked.push(tokio::spawn(async move {
                engine
                    .read(move |conn| {
                        started_tx.send(()).unwrap();
                        let _ = release_rx.recv();
                        conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                    })
                    .await
            }));
        }
        drop(release_rx);
        for _ in 0..2 {
            started_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("both parked reads should start");
        }
        drop(started_tx);

        let mut queued = Vec::new();
        for _ in 0..9 {
            let engine = std::sync::Arc::clone(&target);
            queued.push(tokio::spawn(async move {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.read(|conn| conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))),
                )
                .await
            }));
        }
        time::sleep(Duration::from_millis(250)).await;

        let installer = std::sync::Arc::clone(&target);
        let restore = tokio::time::timeout(
            Duration::from_secs(10),
            installer.install_snapshot(snapshot),
        )
        .await
        .unwrap_or_else(|_| panic!("the restore was gated behind a read blocked on the queue"));
        restore.expect("the restore must succeed");
        drop(installer);

        // Nothing was released to let the restore finish: the parked reads are still parked, and the
        // read with no slot is answered by the closing pool, which is the promise a closing pool
        // makes.  It is never left waiting.
        let release = release_tx.clone();
        drop(release_tx);
        release.send(()).unwrap();
        release.send(()).unwrap();
        drop(release);
        for read in parked {
            let _ = read.await;
        }
        for read in queued {
            let answered = read
                .await
                .expect("the queued read task")
                .expect("a read blocked on the queue is answered, never left waiting");
            assert!(
                matches!(answered, Ok(_) | Err(ExternalError::Pool(_))),
                "the queued read answered with something it cannot: {answered:?}"
            );
        }

        assert_eq!(
            count_items(&target).await,
            1,
            "the restored rows are what reads see"
        );

        std::sync::Arc::try_unwrap(target)
            .ok()
            .expect("all test handles should be dropped")
            .shutdown()
            .await
            .unwrap();
    }

    /// A read that races a snapshot restore answers, and never waits on a connection that is gone.
    ///
    /// A queued read carries its reply senders inside its own closure, so a request left in the
    /// queue of a pool the restore has closed keeps its own reply channel connected, and a caller
    /// waiting on it waits forever.  The restore's shutdowns and the reads already accepted sit in
    /// front of each other, so this walks that window with every read on a timeout: the answer is
    /// the row of one of the two SQLite generations, or a closed pool, and it is never a stall.
    #[tokio::test]
    async fn a_read_racing_a_snapshot_restore_answers() {
        let source_dir = TestDir::new("racing-source");
        let source = TestEngine::open(options(&source_dir)).await.unwrap();
        source
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        source
            .apply_committed(
                commit(2, "insert-v1"),
                TestOperation::Insert {
                    id: 1,
                    value: "restored",
                },
            )
            .await
            .unwrap();
        let snapshot = source.build_snapshot().await.unwrap();
        source.shutdown().await.unwrap();

        let target_dir = TestDir::new("racing-target");
        let target = std::sync::Arc::new(TestEngine::open(options(&target_dir)).await.unwrap());
        target
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();

        let mut reads = Vec::new();
        for _ in 0..8 {
            let engine = std::sync::Arc::clone(&target);
            reads.push(tokio::spawn(async move {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.read(|conn| conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))),
                )
                .await
            }));
        }
        let installer = std::sync::Arc::clone(&target);
        let restore = tokio::time::timeout(
            Duration::from_secs(20),
            installer.install_snapshot(snapshot),
        )
        .await
        .unwrap_or_else(|_| panic!("the restore never completed against racing reads"));
        restore.expect("the restore must succeed");
        drop(installer);

        for read in reads {
            let answered = read
                .await
                .expect("the read task")
                .expect("every read racing the restore answered, none was left waiting");
            // The answer is a row of one of the two SQLite generations, or a closed pool: the
            // test is about the answer arriving at all, not about which generation it came from.
            assert!(
                matches!(answered, Ok(_) | Err(ExternalError::Pool(_))),
                "the racing read answered with something it cannot: {answered:?}"
            );
        }

        assert_eq!(
            count_items(&target).await,
            1,
            "the restored rows are what reads see"
        );

        std::sync::Arc::try_unwrap(target)
            .ok()
            .expect("all test handles should be dropped")
            .shutdown()
            .await
            .unwrap();
    }

    #[test]
    fn external_codec_rejects_trailing_bytes() {
        let mut bytes = TestOperation::encode_receipt(&TestReceipt::Created).unwrap();
        assert_eq!(
            TestOperation::decode_receipt(&bytes).unwrap(),
            TestReceipt::Created
        );
        bytes.push(0);
        assert!(
            TestOperation::decode_receipt(&bytes)
                .unwrap_err()
                .contains("trailing bytes")
        );
        assert!(TestOperation::decode_receipt(b"wrong-prefix").is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_open_keeps_the_owner_lock_until_blocking_setup_finishes() {
        let dir = TestDir::new("cancel-open-setup");
        let options = options(&dir);
        let db_dir = dir.0.join("external_state_machine/db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("external.sqlite");
        let lock_conn = Connection::open(&db_path).unwrap();
        lock_conn.pragma_update(None, "page_size", 4096).unwrap();
        lock_conn
            .pragma_update(None, "auto_vacuum", "INCREMENTAL")
            .unwrap();
        lock_conn
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        lock_conn
            .execute("CREATE TABLE adopted (id INTEGER PRIMARY KEY)", [])
            .unwrap();
        // WAL readers can still preflight this database, while the writer side of the open waits
        // for this transaction. That gives the test a real blocking setup phase without a hook.
        lock_conn.execute("BEGIN IMMEDIATE", []).unwrap();

        let opening = tokio::spawn(TestEngine::adopt_existing_projection(options.clone()));
        let dirty = dir.0.join("external_state_machine/dirty");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !dirty.exists() {
            assert!(
                !opening.is_finished(),
                "the open finished before its blocking setup could be paused"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "the open did not write its initial marker"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !opening.is_finished(),
            "the SQLite write transaction did not pause the open"
        );

        opening.abort();
        let _ = opening.await;
        let concurrent = tokio::time::timeout(
            Duration::from_secs(2),
            TestEngine::adopt_existing_projection(options.clone()),
        )
        .await
        .expect("the concurrent open should answer while setup is paused");
        let concurrent_description = match &concurrent {
            Ok(_) => "unexpected success".to_string(),
            Err(err) => err.to_string(),
        };
        let concurrent_locked = matches!(concurrent, Err(ExternalError::Locked(_)));
        assert!(dirty.exists(), "cancellation removed the initial marker");

        lock_conn.execute("ROLLBACK", []).unwrap();
        assert!(
            concurrent_locked,
            "a second open acquired the owner lock during detached setup: {concurrent_description}"
        );

        // The detached setup finishes, drops its connections and guards, and only then permits a
        // fresh open. Adoption created the metadata before its result was discarded.
        let mut reopened = None;
        for _ in 0..100 {
            match TestEngine::open(options.clone()).await {
                Ok(engine) => {
                    reopened = Some(engine);
                    break;
                }
                Err(ExternalError::Locked(_)) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(err) => panic!("the detached setup did not leave a reusable projection: {err}"),
            }
        }
        let reopened = reopened.expect("the owner lock was not released after setup finished");
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn durability_is_explicit_and_unclean_replayable_off_fails_closed() {
        let dir = TestDir::new("durability");
        let full_options = options(&dir);
        assert_eq!(full_options.durability, ExternalDurability::Full);
        let full = TestEngine::open(full_options.clone()).await.unwrap();
        assert_eq!(full.synchronous_for_test().await.unwrap(), 2);
        assert!(matches!(
            TestEngine::open(full_options.clone()).await.err().unwrap(),
            ExternalError::Locked(_)
        ));

        let mut off_options = full_options.clone();
        off_options.durability = ExternalDurability::ReplayableOff;
        assert!(matches!(
            TestEngine::open(off_options.clone()).await.err().unwrap(),
            ExternalError::Locked(_)
        ));
        assert!(
            dir.0
                .join("external_state_machine/db/external.sqlite")
                .exists()
        );
        full.shutdown().await.unwrap();

        let mut normal_options = full_options.clone();
        normal_options.durability = ExternalDurability::Normal;
        let normal = TestEngine::open(normal_options.clone()).await.unwrap();
        assert_eq!(normal.synchronous_for_test().await.unwrap(), 1);
        normal.shutdown().await.unwrap();

        let off = TestEngine::open(off_options.clone()).await.unwrap();
        assert_eq!(off.synchronous_for_test().await.unwrap(), 0);
        off.shutdown().await.unwrap();

        let dirty = dir.0.join("external_state_machine/dirty");
        write_dirty_marker(&dirty, DIRTY_OFF).unwrap();
        assert!(matches!(
            TestEngine::open(off_options.clone()).await.err().unwrap(),
            ExternalError::RebuildRequired(_)
        ));
        let rebuilt = TestEngine::rebuild_projection(off_options.clone())
            .await
            .unwrap();
        assert!(rebuilt.last_applied().await.unwrap().is_none());
        rebuilt.shutdown().await.unwrap();
        assert!(matches!(
            TestEngine::rebuild_projection(off_options.clone())
                .await
                .err()
                .unwrap(),
            ExternalError::RebuildNotRequired(_)
        ));

        write_dirty_marker(&dirty, DIRTY_OFF).unwrap();
        assert!(matches!(
            TestEngine::open(full_options.clone()).await.err().unwrap(),
            ExternalError::RebuildRequired(_)
        ));
        TestEngine::rebuild_projection(full_options.clone())
            .await
            .unwrap()
            .shutdown()
            .await
            .unwrap();

        write_dirty_marker(&dirty, DIRTY_POISONED).unwrap();
        assert!(matches!(
            TestEngine::open(normal_options.clone())
                .await
                .err()
                .unwrap(),
            ExternalError::RebuildRequired(_)
        ));
        TestEngine::rebuild_projection(normal_options)
            .await
            .unwrap()
            .shutdown()
            .await
            .unwrap();

        write_dirty_marker(&dirty, DIRTY_FULL).unwrap();
        TestEngine::open(full_options)
            .await
            .unwrap()
            .shutdown()
            .await
            .unwrap();

        assert_eq!(
            Sha256Digest::of("abc").0,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[tokio::test]
    async fn typed_write_boundary_cannot_be_bypassed() {
        let dir = TestDir::new("write-boundary");
        let engine = TestEngine::open(options(&dir)).await.unwrap();
        engine
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();

        let tamper = engine
            .apply_committed(commit(2, "tamper-v1"), TestOperation::TamperMetadata)
            .await
            .unwrap_err();
        assert!(matches!(
            tamper,
            ExternalApplyError::Operation(TestOperationError::Sqlite(_))
        ));
        assert_eq!(
            engine
                .last_applied()
                .await
                .unwrap()
                .unwrap()
                .commit
                .sequence,
            CommitSequence(1)
        );

        let bypass = engine
            .read(|conn| {
                conn.pragma_update(None, "query_only", false)?;
                conn.execute("INSERT INTO items (id, value) VALUES (99, 'bypass')", [])?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(bypass, ExternalError::Sqlite(_)));
        assert_eq!(count_items(&engine).await, 0);

        engine
            .apply_committed(
                commit(2, "insert-v1"),
                TestOperation::Insert {
                    id: 1,
                    value: "one",
                },
            )
            .await
            .unwrap();
        assert_eq!(count_items(&engine).await, 1);
        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn online_backup_snapshot_preserves_implicit_rowids() {
        let source_dir = TestDir::new("rowid-source");
        let source = TestEngine::open(options(&source_dir)).await.unwrap();
        source
            .apply_committed(
                commit(1, "create-implicit-v1"),
                TestOperation::CreateImplicit,
            )
            .await
            .unwrap();
        source
            .apply_committed(
                commit(2, "insert-implicit-first-v1"),
                TestOperation::InsertImplicit { value: "first" },
            )
            .await
            .unwrap();
        source
            .apply_committed(
                commit(3, "insert-implicit-second-v1"),
                TestOperation::InsertImplicit { value: "second" },
            )
            .await
            .unwrap();
        source
            .apply_committed(
                commit(4, "delete-implicit-first-v1"),
                TestOperation::DeleteImplicit { rowid: 1 },
            )
            .await
            .unwrap();
        let snapshot = source.build_snapshot().await.unwrap();
        assert_eq!(
            snapshot.evidence.snapshot_format,
            EXTERNAL_SQLITE_SNAPSHOT_FORMAT
        );
        assert!(snapshot.evidence.sqlite_page_size > 0);
        let evidence = &snapshot.evidence;
        assert_eq!(
            ExternalSnapshotEvidence::from_manifest(
                evidence.format_version,
                evidence.snapshot_format.clone(),
                evidence.snapshot_id.clone(),
                evidence.application_id.clone(),
                evidence.initial_sequence,
                evidence.initial_state_schema,
                evidence.receipt_codec.clone(),
                evidence.checkpoint.clone(),
                evidence.receipt_floor,
                evidence.receipt_retention,
                evidence.max_receipt_bytes,
                evidence.sqlite_page_size,
                evidence.sqlite_bytes,
                evidence.sqlite_sha256,
            ),
            evidence.clone()
        );
        source.shutdown().await.unwrap();

        let target_dir = TestDir::new("rowid-target");
        let target = TestEngine::open(options(&target_dir)).await.unwrap();
        target.install_snapshot(snapshot).await.unwrap();
        let rowid = target
            .read(|conn| {
                conn.query_row("SELECT rowid FROM implicit_ids", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .unwrap();
        assert_eq!(rowid, 2);
        target.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn oversized_receipt_rolls_back_operation_and_frontier() {
        let dir = TestDir::new("receipt-limit");
        let mut small = options(&dir);
        small.max_receipt_bytes = 32;
        let engine = TestEngine::open(small.clone()).await.unwrap();
        engine
            .apply_committed(commit(1, "create-v1"), TestOperation::Create)
            .await
            .unwrap();
        let err = engine
            .apply_committed(
                commit(2, "large-v1"),
                TestOperation::Reject(
                    "this receipt is deliberately much larger than thirty-two bytes",
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ExternalApplyError::Engine(ExternalError::ReceiptTooLarge { .. })
        ));
        assert_eq!(
            engine
                .last_applied()
                .await
                .unwrap()
                .unwrap()
                .commit
                .sequence,
            CommitSequence(1)
        );
        engine.shutdown().await.unwrap();

        let engine = TestEngine::open(small).await.unwrap();
        assert_eq!(
            engine
                .apply_committed(
                    commit(2, "insert-v1"),
                    TestOperation::Insert {
                        id: 1,
                        value: "one",
                    },
                )
                .await
                .unwrap(),
            ApplyOutcome::Applied(TestReceipt::Inserted(1))
        );
        engine.shutdown().await.unwrap();
    }
}
