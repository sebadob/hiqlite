use crate::helpers::{deserialize_serde, serialize_serde};
use crate::migration::Migration;
use crate::query::rows::{ColumnInfo, RowValues, RowsOwnedChecked, ValueOwned};
use crate::store::logs;
use crate::store::state_machine::sqlite::TypeConfigSqlite;
use crate::store::state_machine::sqlite::param::{bind_params, param_bind_positions};
use crate::store::state_machine::sqlite::state_machine;
use crate::store::state_machine::sqlite::state_machine::{
    Params, StateMachineData, StoredSnapshot,
};
use crate::store::state_machine::sqlite::transaction_env::{
    TransactionEnv, TransactionParamContext,
};
use crate::{AppliedMigration, Error, Param};
use flume::RecvError;
use openraft::type_config::alias::{LogIdOf, StoredMembershipOf};
use rusqlite::backup::Progress;
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::fallible_streaming_iterator::FallibleStreamingIterator;
use rusqlite::types::Value;
use rusqlite::{Batch, CachedStatement, Rows, Transaction};
use std::borrow::Cow;
use std::default::Default;
use std::io;
use std::ops::Sub;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use thread_priority::ThreadPriority;
use tokio::sync::oneshot;
use tokio::{fs, runtime, task, time};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

#[derive(Debug)]
pub enum WriterRequest {
    Query(Query),
    Migrate(Migrate),
    Snapshot(SnapshotRequest),
    SnapshotApply((String, oneshot::Sender<Result<(), Error>>)),
    MetadataRead(oneshot::Sender<StateMachineData>),
    MetadataMembership(MetaMembershipRequest),
    /// Advances the writer's acknowledged apply position for an entry that has no database
    /// effect of its own, such as a backup trigger.
    Applied(AppliedRequest),
    /// Checks the freelist and reclaims free pages when they exceed the threshold. Sent by the
    /// state machine at the end of each apply batch - the natural "end of a write chunk" - so
    /// vacuuming happens automatically as a consequence of write activity, with no timer or
    /// cron. Reclaims all free pages in one pass; capping the page count would let the freelist
    /// grow unboundedly under high write traffic.
    VacuumCheck,
    /// Answers with the writer's current `StateMachineData` after its queue drains: the
    /// acknowledged apply position, which is the only safe boundary for a snapshot build.
    Shutdown(oneshot::Sender<Result<(), Error>>),
    #[allow(clippy::upper_case_acronyms)]
    RTT(RTTRequest),
}

/// Free pages (at 4KB each) above which an incremental vacuum runs. 4096 pages = 16MB. Below
/// this the freelist is small enough to ignore; above it the file is holding meaningful dead
/// space that should be reclaimed.
const VACUUM_FREELIST_THRESHOLD: i64 = 4096;

/// The `PRAGMA auto_vacuum` result value for incremental mode.
const AUTO_VACUUM_INCREMENTAL: i64 = 2;

/// Matches transaction control after leading whitespace and comments in one prepared statement.
static MARKED_MIGRATION_TRANSACTION_CONTROL: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?is)^\s*(?:(?:--[^\n]*(?:\n|$)|/\*.*?\*/)\s*)*",
            r"(?:BEGIN|COMMIT|END|ROLLBACK|SAVEPOINT|RELEASE)\b",
        ))
        .expect("the marked migration transaction control regex is valid")
    });

#[derive(Debug)]
pub enum Query {
    Execute(SqlExecute),
    ExecuteReturning(SqlExecuteReturning),
    Transaction(SqlTransaction),
    Batch(SqlBatch),
}

#[derive(Debug)]
pub struct SqlExecute {
    pub sql: Cow<'static, str>,
    pub params: Params,
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub tx: oneshot::Sender<Result<usize, Error>>,
}

#[derive(Debug)]
pub struct SqlExecuteReturning {
    pub sql: Cow<'static, str>,
    pub params: Params,
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub tx: oneshot::Sender<Result<RowsOwnedChecked, Error>>,
}

#[derive(Debug)]
pub struct SqlTransaction {
    pub queries: Vec<state_machine::Query>,
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub tx: oneshot::Sender<Result<Vec<Result<usize, Error>>, Error>>,
}

#[derive(Debug)]
pub struct SqlBatch {
    pub sql: Cow<'static, str>,
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub tx: oneshot::Sender<Result<Vec<Result<usize, Error>>, Error>>,
}

#[derive(Debug)]
pub struct Migrate {
    pub migrations: Vec<Migration>,
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub tx: oneshot::Sender<Result<(), Error>>,
}

#[derive(Debug)]
pub struct SnapshotRequest {
    /// The identity the published file carries in its `_metadata` row. It names the file itself, so a
    /// snapshot never claims another file as its own - the classic seed and the test twin both pass
    /// their own name here.
    pub snapshot_id: String,
    pub path: String,
    pub ack: oneshot::Sender<Result<SnapshotResponse, io::Error>>,
}

#[derive(Debug)]
pub struct SnapshotResponse {
    pub meta: StateMachineData,
}

#[derive(Debug)]
pub struct MetaPersistRequest {
    pub data: StateMachineData,
    // pub data: Vec<u8>,
    pub ack: flume::Sender<()>, // TODO flume only needed for sync `drop()` -> convert to oneshot after being fixed
}

#[derive(Debug)]
pub struct MetaMembershipRequest {
    pub last_membership: StoredMembershipOf<TypeConfigSqlite>,
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub ack: oneshot::Sender<()>,
}

#[derive(Debug)]
pub struct AppliedRequest {
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub ack: oneshot::Sender<()>,
}

#[derive(Debug)]
pub struct RTTRequest {
    pub last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
    pub ack: oneshot::Sender<()>,
}

#[allow(clippy::blocks_in_conditions)]
#[allow(clippy::too_many_arguments)]
pub fn spawn_writer(
    mut conn: rusqlite::Connection,
    prepared_statement_cache_capacity: usize,
    path_lock_file: String,
    log_statements: bool,
    do_reset_metadata: bool,
    lock_file: std::fs::File,
) -> flume::Sender<WriterRequest> {
    let (tx, rx) = flume::bounded::<WriterRequest>(1);

    thread::spawn(move || {
        let _ = ThreadPriority::Max.set_for_current();

        let mut sm_data = StateMachineData::default();
        let mut shutdown_ack = None;

        // Enforce incremental auto-vacuum mode on the database file. The function checks the
        // file's current mode first and only runs the full VACUUM when the file does not
        // already match - see its doc comment for why the pragma alone cannot convert an
        // existing NONE-mode file.
        if let Err(err) = convert_to_incremental_vacuum(&conn) {
            error!("Cannot enforce incremental auto-vacuum on the database: {err}");
        }

        if do_reset_metadata && let Err(err) = conn.execute("DROP TABLE IF EXISTS _metadata", ()) {
            error!(
                "Error cleaning up _metadata table - ignore this warning, if the DB was empty anyway"
            );
        }

        // we want to handle our metadata manually to not interfere with migrations in apps later on
        conn.execute(
            r"
CREATE TABLE IF NOT EXISTS _metadata
(
    key  TEXT    NOT NULL
        CONSTRAINT _metadata_pk
            PRIMARY KEY,
    data BLOB    NOT NULL
)",
            (),
        )
        .expect("_metadata table creation to always succeed");

        'main: while let Ok(req) = rx.recv() {
            match req {
                WriterRequest::Query(query) => match query {
                    Query::Execute(q) => {
                        sm_data.last_applied_log_id = q.last_applied_log_id;

                        if log_statements {
                            info!("Query::Execute:\n{}\n{:?}", q.sql, q.params);
                        }

                        let res = {
                            let mut stmt = match conn.prepare_cached(q.sql.as_ref()) {
                                Ok(stmt) => stmt,
                                Err(err) => {
                                    error!("Preparing cached query {}: {:?}", q.sql, err);
                                    q.tx.send(Err(Error::PrepareStatement(err.to_string().into())))
                                        .expect("oneshot tx to never be dropped");
                                    continue;
                                }
                            };

                            #[cfg(debug_assertions)]
                            check_stmt_params_count(&stmt, &q.params, &q.sql);

                            if let Err(err) = bind_params(&mut stmt, &q.params) {
                                error!("Error binding params to query {}: {:?}", q.sql, err);
                                q.tx.send(Err(Error::QueryParams(err.to_string().into())))
                                    .expect("oneshot tx to never be dropped");
                                continue;
                            }

                            stmt.raw_execute().map_err(Error::from)
                        };

                        q.tx.send(res).expect("oneshot tx to never be dropped");
                    }

                    Query::ExecuteReturning(q) => {
                        sm_data.last_applied_log_id = q.last_applied_log_id;

                        if log_statements {
                            info!("Query::ExecuteReturning:\n{}\n{:?}", q.sql, q.params);
                        }

                        let res = {
                            let mut stmt = match conn.prepare_cached(q.sql.as_ref()) {
                                Ok(stmt) => stmt,
                                Err(err) => {
                                    error!("Preparing cached query {}: {:?}", q.sql, err);
                                    q.tx.send(Err(Error::PrepareStatement(err.to_string().into())))
                                        .expect("oneshot tx to never be dropped");
                                    continue;
                                }
                            };

                            #[cfg(debug_assertions)]
                            check_stmt_params_count(&stmt, &q.params, &q.sql);

                            let columns = ColumnInfo::mapping_cols_from_stmt(stmt.columns());

                            if let Err(err) = bind_params(&mut stmt, &q.params) {
                                error!("Error binding params to query {}: {:?}", q.sql, err);
                                q.tx.send(Err(Error::QueryParams(err.to_string().into())))
                                    .expect("oneshot tx to never be dropped");
                                continue;
                            }

                            let mut rows = stmt.raw_query();
                            let mut rows_owned = Vec::new();
                            loop {
                                match rows.next() {
                                    Ok(Some(row)) => {
                                        rows_owned
                                            .push(Ok(RowValues::from_row_column(row, &columns)));
                                    }
                                    Ok(None) => {
                                        break;
                                    }
                                    Err(err) => {
                                        rows_owned.push(Err(Error::Sqlite(err.to_string().into())));
                                    }
                                }
                            }

                            let names = columns.into_iter().map(|c| c.name).collect();
                            Ok(RowsOwnedChecked::new(names, rows_owned))
                        };

                        q.tx.send(res).expect("oneshot tx to never be dropped");
                    }

                    Query::Transaction(req) => {
                        sm_data.last_applied_log_id = req.last_applied_log_id;

                        let txn = match conn.transaction() {
                            Ok(txn) => txn,
                            Err(err) => {
                                error!("Opening database transaction: {err:?}");
                                req.tx
                                    .send(Err(Error::Transaction(err.to_string().into())))
                                    .expect("oneshot tx to never be dropped");
                                continue;
                            }
                        };

                        let mut results = Vec::with_capacity(req.queries.len());
                        let mut query_err = None;
                        let mut txn_env = TransactionEnv::default();

                        'outer: for (stmt_index, state_machine::Query { sql, params }) in
                            req.queries.into_iter().enumerate()
                        {
                            if log_statements {
                                info!("Query::Transaction:\n{sql}\n{params:?}");
                            }

                            let mut stmt = match txn.prepare_cached(sql.as_ref()) {
                                Ok(stmt) => stmt,
                                Err(err) => {
                                    let err = format!("Preparing cached query {sql}: {err:?}");
                                    query_err = Some(Error::PrepareStatement(err.clone().into()));
                                    break;
                                }
                            };

                            #[cfg(debug_assertions)]
                            check_stmt_params_count(&stmt, &params, &sql);

                            let positions = param_bind_positions(&stmt, params.len());
                            for (i, param) in params.into_iter().enumerate() {
                                let ctx = TransactionParamContext {
                                    txn: &txn,
                                    env: &mut txn_env,
                                };
                                match param.into_value_txn_ctx(ctx) {
                                    Ok(value) => {
                                        let pos = positions.as_ref().map_or(i + 1, |p| p[i]);
                                        if let Err(err) = stmt.raw_bind_parameter(pos, value) {
                                            let err = format!(
                                                "Error binding param on position {pos} to query \
                                                {sql}: {err:?}"
                                            );
                                            query_err =
                                                Some(Error::QueryParams(err.clone().into()));
                                            break 'outer;
                                        }
                                    }
                                    Err(err) => {
                                        query_err = Some(Error::QueryParams(err));
                                        break 'outer;
                                    }
                                }
                            }

                            let column_count = stmt.column_count();

                            if column_count > 0 {
                                // the statement is potentially "observable", because it returns columns.
                                let mut rows = stmt.raw_query();
                                match rows.next().map_err(Error::from) {
                                    Ok(Some(row)) => {
                                        let mut row_count = 1;

                                        let mut first_row: Vec<Value> =
                                            Vec::with_capacity(column_count);
                                        for col_index in 0..column_count {
                                            match row.get(col_index) {
                                                Ok(v) => first_row.push(v),
                                                Err(err) => {
                                                    query_err = Some(Error::QueryParams(
                                                        format!(
                                                            "Cannot read output column {col_index}: {err}"
                                                        )
                                                        .into(),
                                                    ));
                                                    break 'outer;
                                                }
                                            }
                                        }

                                        'remaining_rows: loop {
                                            match rows.next().map_err(Error::from) {
                                                Ok(Some(_)) => {
                                                    row_count += 1;
                                                }
                                                Ok(None) => {
                                                    break 'remaining_rows;
                                                }
                                                Err(err) => {
                                                    query_err = Some(Error::Transaction(
                                                        err.to_string().into(),
                                                    ));
                                                    break 'outer;
                                                }
                                            }
                                        }

                                        results.push(Ok(row_count));
                                        // this statement is observable because it has output columns:
                                        txn_env.push_observable_stmt(stmt_index, sql, first_row);
                                    }
                                    Ok(None) => {
                                        results.push(Ok(0));
                                    }
                                    Err(err) => {
                                        query_err =
                                            Some(Error::Transaction(err.to_string().into()));
                                        break;
                                    }
                                }
                            } else {
                                let res = stmt.raw_execute().map_err(Error::from);
                                match res {
                                    Ok(r) => {
                                        results.push(Ok(r));
                                    }
                                    Err(err) => {
                                        query_err =
                                            Some(Error::Transaction(err.to_string().into()));
                                        break;
                                    }
                                }
                            }
                        }

                        if let Some(err) = query_err {
                            if let Err(e) = txn.rollback() {
                                error!("Error during txn rollback: {:?}", e);
                            }
                            req.tx
                                .send(Err(err))
                                .expect("oneshot tx to never be dropped");
                        } else {
                            match txn.commit() {
                                Ok(()) => {
                                    req.tx
                                        .send(Ok(results))
                                        .expect("oneshot tx to never be dropped");
                                }
                                Err(err) => {
                                    req.tx
                                        .send(Err(Error::Transaction(err.to_string().into())))
                                        .expect("oneshot tx to never be dropped");
                                }
                            }
                        }
                    }

                    Query::Batch(req) => {
                        sm_data.last_applied_log_id = req.last_applied_log_id;

                        if log_statements {
                            info!("Query::Batch:\n{}", req.sql);
                        }

                        // A batch is one atomic unit: every statement runs inside one
                        // transaction, so a failing statement rolls the whole batch back and the
                        // database is never left with half a logged batch.  Snapshot replays use
                        // the same unit, which is what keeps the user data of a rebuilt snapshot
                        // identical to the live database at the same log boundary.
                        let txn = match conn.transaction() {
                            Ok(txn) => txn,
                            Err(err) => {
                                error!("Opening batch transaction: {err:?}");
                                req.tx
                                    .send(Err(Error::Transaction(err.to_string().into())))
                                    .expect("oneshot tx to never be dropped");
                                continue;
                            }
                        };

                        let mut res = {
                            let mut batch = Batch::new(&txn, req.sql.as_ref());
                            // we can at least assume 2 statements in a batch execute
                            let mut res = Vec::with_capacity(2);
                            let mut err = None;

                            loop {
                                match batch.next() {
                                    Ok(Some(mut stmt)) => match stmt.execute([]) {
                                        Ok(rows) => res.push(Ok(rows)),
                                        Err(sqlite_err) => {
                                            err =
                                                Some(Error::Sqlite(sqlite_err.to_string().into()));
                                            break;
                                        }
                                    },
                                    Ok(None) => break,
                                    Err(e) => {
                                        err = Some(Error::Sqlite(e.to_string().into()));
                                        break;
                                    }
                                }
                            }

                            // `batch` ends here, releasing its borrow of `txn`
                            (res, err)
                        };
                        let (res, err) = res;

                        let res = match err {
                            Some(err) => {
                                // `txn` drops uncommitted: the whole batch is off the database.
                                drop(txn);
                                Err(err)
                            }
                            None => match txn.commit() {
                                Ok(()) => Ok(res),
                                Err(err) => Err(Error::Transaction(err.to_string().into())),
                            },
                        };
                        req.tx.send(res).expect("oneshot tx to never be dropped");
                    }
                },

                WriterRequest::Migrate(req) => {
                    sm_data.last_applied_log_id = req.last_applied_log_id;

                    // `migrate` panics on validation failures (inconsistent DB); only
                    // DB-level errors, e.g. a busy database, come back as a `Result` error
                    let res = migrate(&mut conn, req.migrations, req.last_applied_log_id);

                    if let Err(err) = conn.execute("PRAGMA optimize", []) {
                        error!("Error during 'PRAGMA optimize': {}", err);
                    }

                    req.tx.send(res).expect("oneshot tx to never be dropped");
                }

                WriterRequest::Snapshot(SnapshotRequest {
                    snapshot_id,
                    path,
                    // last_membership,
                    ack,
                }) => {
                    sm_data.last_snapshot_id = Some(snapshot_id);
                    persist_metadata(&conn, &sm_data).expect("Metadata persist to never fail");

                    match create_snapshot(
                        &conn,
                        // snapshot_id,
                        path,
                        // sm_data.last_applied_log_id,
                        // sm_data.last_membership.clone(),
                    ) {
                        Ok(()) => {
                            if let Err(err) = conn.execute("PRAGMA optimize", []) {
                                error!("Error during 'PRAGMA optimize': {}", err);
                            }

                            ack.send(Ok(SnapshotResponse {
                                meta: sm_data.clone(),
                            }))
                        }
                        Err(err) => {
                            error!("Error creating new snapshot: {:?}", err);
                            ack.send(Err(err.into()))
                        }
                    }
                    .expect("snapshot listener to always exists");
                }

                WriterRequest::SnapshotApply((path, ack)) => {
                    let start = Instant::now();
                    info!("Starting snapshot restore from {}", path);
                    let restore_res = conn.restore(
                        "main",
                        path,
                        Some(|p: Progress| {
                            println!("Database restore remaining: {}", p.remaining);
                        }),
                    );
                    if let Err(err) = restore_res {
                        error!("Error during snapshot restore: {:?}", err);
                        ack.send(Err(Error::Sqlite(err.to_string().into())))
                            .expect("snapshot install listener to always exist");
                        continue;
                    }

                    // The backup API copies page 1 too, so the restored header can replace the
                    // live database's WAL and incremental settings with older snapshot values.
                    // Re-enforce both before serving another batch or acknowledging the install.
                    if let Err(err) = conn
                        .pragma_update(None, "journal_mode", "WAL")
                        .and_then(|()| convert_to_incremental_vacuum(&conn))
                    {
                        error!("Error enforcing SQLite pragmas after snapshot restore: {err}");
                        ack.send(Err(Error::Sqlite(err.to_string().into())))
                            .expect("snapshot install listener to always exist");
                        continue;
                    }

                    if let Err(err) = conn.execute("PRAGMA optimize", []) {
                        error!("Error during 'PRAGMA optimize': {}", err);
                    }

                    info!(
                        "Snapshot restore finished after {} ms",
                        start.elapsed().as_millis()
                    );

                    // A successful restore must yield readable metadata - otherwise the
                    // snapshot is corrupt and there is no consistent state to continue from.
                    sm_data = conn
                        .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |row| {
                            let meta_bytes: Vec<u8> = row.get(0)?;
                            let metadata: StateMachineData =
                                deserialize_serde(&meta_bytes).expect("Metadata to deserialize ok");
                            Ok(metadata)
                        })
                        .expect("Metadata query to always succeed");

                    ack.send(Ok(()))
                        .expect("snapshot install listener to always exist");
                }

                WriterRequest::MetadataRead(ack) => {
                    if sm_data.last_applied_log_id.is_none() {
                        let mut stmt = conn
                            .prepare_cached("SELECT data FROM _metadata WHERE key = 'meta'")
                            .expect("Metadata read prepare to always succeed");

                        match stmt.query_row((), |row| {
                            let bytes: Vec<u8> = row.get(0)?;
                            Ok(bytes)
                        }) {
                            // a present but corrupt metadata row leaves no known log
                            // position - fail hard rather than guess
                            Ok(bytes) => {
                                sm_data =
                                    deserialize_serde(&bytes).expect("Metadata to deserialize ok");
                            }
                            Err(err) => {
                                warn!("No metadata exists inside the DB yet");
                            }
                        }
                    }

                    ack.send(sm_data.clone())
                        .expect("metadata read listener to always exist");
                }

                WriterRequest::MetadataMembership(req) => {
                    sm_data.last_membership = req.last_membership;
                    sm_data.last_applied_log_id = req.last_applied_log_id;
                    req.ack
                        .send(())
                        .expect("membership ack listener to always exist");
                }

                WriterRequest::Applied(req) => {
                    sm_data.last_applied_log_id = req.last_applied_log_id;
                    req.ack
                        .send(())
                        .expect("applied ack listener to always exist");
                }

                WriterRequest::VacuumCheck => {
                    // End of a write chunk: reclaim free pages when they exceed the threshold.
                    // `freelist_count` is a cheap header read. The incremental vacuum reclaims
                    // all free pages in one pass - capping the page count would let the freelist
                    // grow unboundedly under high write traffic.
                    reclaim_free_pages(&conn);
                }

                WriterRequest::RTT(req) => {
                    sm_data.last_applied_log_id = req.last_applied_log_id;
                    req.ack.send(()).expect("rtt ack listener to always exist");
                }

                WriterRequest::Shutdown(ack) => {
                    shutdown_ack = Some(ack);
                    break;
                }
            }
        }

        warn!("SQL writer is shutting down");

        let result = finish_shutdown(conn, &sm_data, lock_file, &path_lock_file);
        if let Some(ack) = shutdown_ack {
            let _ = ack.send(result);
        } else if let Err(err) = result {
            error!("SQLite writer shutdown failed: {err}");
        }
    });

    tx
}

fn finish_shutdown(
    conn: rusqlite::Connection,
    metadata: &StateMachineData,
    lock_file: std::fs::File,
    path_lock_file: &str,
) -> Result<(), Error> {
    let persisted = persist_metadata(&conn, metadata);
    if persisted.is_ok()
        && let Err(err) = conn.execute("PRAGMA optimize", [])
    {
        error!("Error during 'PRAGMA optimize': {err}");
    }
    let closed = conn.close().map_err(|(_, err)| err);
    persisted.and(closed)?;

    // Keep the crash marker if persisting metadata or closing the connection failed.
    drop(lock_file);
    match std::fs::remove_file(path_lock_file) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::Sqlite(
            format!("Cannot remove SQLite crash marker {path_lock_file}: {err}").into(),
        )),
    }
}

#[inline]
pub(crate) fn persist_metadata(
    conn: &rusqlite::Connection,
    metadata: &StateMachineData,
) -> Result<(), rusqlite::Error> {
    let meta_bytes = serialize_serde(metadata);
    let mut stmt = conn.prepare("REPLACE INTO _metadata (key, data) VALUES ('meta', $1)")?;
    stmt.execute([meta_bytes])?;
    Ok(())
}

#[cfg(debug_assertions)]
pub(crate) fn check_stmt_params_count(stmt: &CachedStatement, params: &[Param], sql: &str) {
    if stmt.parameter_count() != params.len() {
        error!(
            r"

!!!!!!!!!!!!!!!!!!!!!!!
!!!!!!!!!!!!!!!!!!!!!!!
!!!!!!!!!!!!!!!!!!!!!!!

Parameter count of Statement:

{}

does not match the given parameter count!

Expected: {}
Got:      {}

!!!!!!!!!!!!!!!!!!!!!!!
!!!!!!!!!!!!!!!!!!!!!!!
!!!!!!!!!!!!!!!!!!!!!!!
",
            sql,
            stmt.parameter_count(),
            params.len()
        );
    }
}

#[inline]
fn create_snapshot(conn: &rusqlite::Connection, path: impl AsRef<Path>) -> Result<(), Error> {
    // The writer is a single task and publishes into a fresh, randomly named file: it never
    // mutates or removes a file another operation could be using, so it needs no lock.
    vacuum_publish(conn, path.as_ref(), |_| Ok(()))
}

fn vacuum_publish(
    conn: &rusqlite::Connection,
    path: &Path,
    prepare: impl FnOnce(&Path) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut path_temp = path.to_path_buf();
    path_temp.add_extension("tmp");
    // escape single quotes so a folder name containing ' cannot break (or inject into) the SQL literal
    let q = format!(
        "VACUUM main INTO '{}'",
        path_temp
            .as_os_str()
            .to_str()
            .unwrap_or_default()
            .replace('\'', "''")
    );
    let publish = (|| -> Result<(), Error> {
        conn.execute(&q, ())
            .map_err(|err| Error::Sqlite(err.to_string().into()))?;
        prepare(&path_temp)?;
        std::fs::OpenOptions::new()
            .read(true)
            .write(cfg!(windows))
            .open(&path_temp)?
            .sync_data()?;
        std::fs::rename(&path_temp, path)?;
        Ok(())
    })();
    if publish.is_err() {
        let _ = std::fs::remove_file(&path_temp);
    }
    publish?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_data()?;
    }
    Ok(())
}

fn reclaim_free_pages(conn: &rusqlite::Connection) {
    let free = match conn.query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0)) {
        Ok(free) => free,
        Err(err) => {
            warn!("Error reading freelist_count: {err}");
            return;
        }
    };
    if free <= VACUUM_FREELIST_THRESHOLD {
        return;
    }

    // Reclaim ALL free pages. Capping the page count per call would let the freelist grow
    // unboundedly under high write traffic, where new free pages arrive faster than a fixed
    // budget can reclaim them. Without the argument, SQLite moves every free page to the
    // beginning of the file in one pass.
    let result = (|| -> Result<(), rusqlite::Error> {
        let mut stmt = conn.prepare("PRAGMA incremental_vacuum")?;
        let mut rows = stmt.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    })();
    if let Err(err) = result {
        warn!("Error during incremental vacuum: {err}");
    }
}

/// Enforces incremental auto-vacuum mode on the database file.
///
/// Why the pragma alone cannot do this on an existing NONE-mode file, verified against the
/// SQLite 3.55 source and empirically: preparing any statement reads page 1, which fixes the
/// page size and loads the auto-vacuum flags from the file header. `PRAGMA
/// auto_vacuum=INCREMENTAL` then only arms a per-connection `nextAutovac` value.
/// `sqlite3BtreeSetAutoVacuum` refuses the in-memory change with `SQLITE_READONLY` because the
/// requested on/off boolean differs from the file's, the pragma handler swallows that return
/// code so no error surfaces, and nothing reaches the file - the armed value dies with the
/// connection. Only a `VACUUM` on the same connection applies it: VACUUM rebuilds the file and
/// writes the new mode into the header, in WAL mode too. Two cases need no VACUUM: on a
/// FULL-mode file the boolean matches, so the pragma writes the incremental header cookie
/// itself (the pointer maps already exist), and on a fresh database the mode is persisted with
/// the first table write.
///
/// The check reads the file's current mode before deciding anything: the refused set leaves the
/// in-memory flags at the file's values, so the query answers with what is on disk. A full
/// VACUUM rewrites the entire database file, so it runs only when the file does not already
/// match the desired layout - on every later startup the mode is on disk already and the
/// rewrite would be pure cost while the writer queue stalls behind it. The writer owns the
/// file, so this runs on the writer thread before any request is served. Page size is deliberately
/// not part of the skip check: once WAL is active SQLite cannot change it with `VACUUM`, so an
/// incremental file with another page size must not be rewritten on every startup.
fn convert_to_incremental_vacuum(conn: &rusqlite::Connection) -> Result<(), rusqlite::Error> {
    let auto_vacuum: i64 = conn.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
    if auto_vacuum == AUTO_VACUUM_INCREMENTAL {
        return Ok(());
    }

    conn.pragma_update(None, "page_size", 4096)?;
    conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    debug!("VACUUMing the database to enforce incremental auto-vacuum");
    let start = Instant::now();
    conn.execute("VACUUM", ())?;
    info!("VACUUM finished after {} ms", start.elapsed().as_millis());
    Ok(())
}

pub(crate) fn migrate(
    conn: &mut rusqlite::Connection,
    mut migrations: Vec<Migration>,
    last_applied_log_id: Option<LogIdOf<TypeConfigSqlite>>,
) -> Result<(), Error> {
    // The migration `ts` must be identical on all nodes: the wall clock would diverge, the
    // raft log id is deterministic.
    let migration_ts = last_applied_log_id.map_or(0, |l| l.index.cast_signed());

    info!("Applying database migrations");

    create_migrations_table(conn)?;

    let mut last_applied = last_applied_migration(conn, &migrations)?;
    debug!("Last applied migration: {}", last_applied);
    migrations.retain(|m| m.id > last_applied);
    debug!(
        "Leftover migrations to apply: {:?}",
        migrations.iter().map(|m| format!("{}_{}", m.id, m.name))
    );

    // Build the directive regex on first use and release it when this function returns.
    let mut directive = None;
    for migration in migrations {
        if migration.id != last_applied + 1 {
            // Migrations are compile-time; a gap in the applied ids means a broken deployment.
            panic!(
                "Migration index has a gap between {} and {}",
                last_applied, migration.id
            );
        }
        last_applied = migration.id;

        if migration.disables_foreign_keys(&mut directive) {
            apply_migration_fk_off(conn, &migration, migration_ts)?;
        } else {
            let txn = conn.transaction()?;
            apply_migration(txn, &migration, migration_ts)?;
        }
    }

    Ok(())
}

#[inline]
fn create_migrations_table(conn: &rusqlite::Connection) -> Result<(), Error> {
    conn.execute(
        r"
    CREATE TABLE IF NOT EXISTS _migrations
    (
        id   INTEGER    NOT NULL
            CONSTRAINT _migrations_pk
                PRIMARY KEY,
        name TEXT       NOT NULL,
        ts   INTEGER    NOT NULL,
        hash TEXT       NOT NULL
    )
    ",
        [],
    )?;

    Ok(())
}

/// Validates the already applied migrations against the given ones and returns the
/// start index for new to apply migrations, if everything was ok.
#[inline]
fn last_applied_migration(
    conn: &rusqlite::Connection,
    migrations: &[Migration],
) -> Result<u32, Error> {
    if migrations.is_empty() {
        return Err(Error::Error("Received empty migrations".into()));
    }

    // We need the first id to skip all other existing migrations in the DB.
    // The client is optimized to reduce requests and strip out already existing ones.
    let first_id = migrations.first().as_ref().unwrap().id;

    if first_id > 1 {
        // double check, that we actually have the correct amount of migrations already applied.
        let mut stmt = conn.prepare("SELECT COUNT(*) AS count FROM _migrations WHERE id < $1")?;
        let count: u32 = stmt.query_row([first_id], |row| {
            let count: u32 = row.get("count")?;
            Ok(count)
        })?;
        if count < first_id - 1 {
            panic!(
                "Received optimized migrations starting at id '{first_id}' but found only \
                {count} already applied"
            );
        }
    }

    let mut stmt = conn.prepare("SELECT * FROM _migrations WHERE id >= $1 ORDER BY id ASC")?;
    let already_applied: Vec<AppliedMigration> = stmt
        .query_map([first_id], |row| {
            Ok(AppliedMigration {
                id: row.get(0)?,
                name: row.get(1)?,
                ts: row.get(2)?,
                hash: row.get(3)?,
            })
        })?
        .map(|r| r.expect("_migrations table corrupted"))
        .collect();

    // We can safely set the last_applied here because we checked it would have thrown an error
    // earlier otherwise already.
    let applied_offset = (first_id - 1) as usize;
    let mut last_applied = first_id - 1;
    for applied in already_applied {
        if last_applied + 1 != applied.id {
            // Applied migrations must match the embedded ones exactly - anything else
            // means an inconsistent DB that must not keep running.
            panic!(
                "Applied migrations order mismatch: expected {}, got {}",
                last_applied + 1,
                applied.id
            );
        }
        last_applied = applied.id;

        match migrations.get(last_applied as usize - 1 - applied_offset) {
            None => panic!("Missing migration with id {last_applied}"),
            Some(migration) => {
                if applied.id != migration.id {
                    panic!(
                        "Migration id mismatch: applied {}, given {}\n{migrations:?}",
                        applied.id, migration.id
                    );
                }

                if applied.name != migration.name {
                    panic!(
                        "Name for migration {} has changed: applied {}, given {}\n{migrations:?}",
                        migration.id, applied.name, migration.name
                    );
                }

                if applied.hash != migration.hash {
                    panic!(
                        "Hash for migration {} has changed: applied {}, given {}\n{migrations:?}",
                        migration.id, applied.hash, migration.hash
                    );
                }
            }
        }
    }

    Ok(last_applied)
}

#[inline]
fn apply_migration(
    txn: rusqlite::Transaction,
    migration: &Migration,
    migration_ts: i64,
) -> Result<(), Error> {
    execute_migration(&txn, migration, migration_ts, false)?;
    txn.commit()?;
    Ok(())
}

/// Rejects transaction control before the current statement executes. Earlier statements remain
/// inside the caller's transaction and roll back on this error. SQLite's batch splitter keeps
/// trigger bodies in their surrounding `CREATE TRIGGER`.
fn validate_marked_migration_statement(
    stmt: &rusqlite::Statement,
    migration: &Migration,
) -> Result<(), Error> {
    let statement_sql = stmt.expanded_sql().ok_or_else(|| {
        Error::Error(
            format!(
                "cannot inspect migration {} {}",
                migration.id, migration.name
            )
            .into(),
        )
    })?;
    if MARKED_MIGRATION_TRANSACTION_CONTROL.is_match(&statement_sql) {
        return Err(Error::Error(
            format!(
                "migration {} {} contains transaction control, which is not allowed",
                migration.id, migration.name
            )
            .into(),
        ));
    }

    Ok(())
}

/// Applies one opted-in migration with foreign keys disabled outside its transaction.
///
/// # Panics
///
/// Panics when foreign keys cannot be restored, because this shared connection must not serve
/// another write with enforcement disabled.
fn apply_migration_fk_off(
    conn: &mut rusqlite::Connection,
    migration: &Migration,
    migration_ts: i64,
) -> Result<(), Error> {
    let result = match disable_foreign_keys(conn) {
        Ok(()) => apply_migration_fk_off_txn(conn, migration, migration_ts),
        Err(err) => Err(err),
    };

    if let Err(restore_err) = set_foreign_keys(conn, true) {
        panic!(
            "failed to restore foreign keys after migration {} {}: {restore_err}. \
            Migration result: {result:?}",
            migration.id, migration.name
        );
    }

    result
}

/// Runs the marked migration and its bookkeeping in one transaction, then checks and commits it.
fn apply_migration_fk_off_txn(
    conn: &mut rusqlite::Connection,
    migration: &Migration,
    migration_ts: i64,
) -> Result<(), Error> {
    let txn = conn.transaction()?;
    let result = match execute_migration(&txn, migration, migration_ts, true) {
        Ok(()) => check_foreign_keys(&txn),
        Err(err) => Err(err),
    };

    if let Err(err) = result {
        return match txn.rollback() {
            Ok(()) => Err(err),
            Err(rollback_err) => Err(Error::Error(
                format!("{err}. Migration rollback also failed: {rollback_err}").into(),
            )),
        };
    }

    // `commit` consumes the transaction. Its drop behavior rolls back a failed commit before the
    // error reaches this caller, so foreign keys can be restored outside a transaction here.
    txn.commit()?;
    Ok(())
}

/// Executes the migration SQL and its `_migrations` insert without committing the transaction.
fn execute_migration(
    txn: &rusqlite::Transaction,
    migration: &Migration,
    migration_ts: i64,
    reject_transaction_control: bool,
) -> Result<(), Error> {
    info!(
        "Applying database migration {} {}",
        migration.id, migration.name
    );

    let sql = String::from_utf8_lossy(&migration.content);
    let mut batch = Batch::new(txn, &sql);

    while let Some(mut stmt) = batch.next()? {
        if reject_transaction_control {
            validate_marked_migration_statement(&stmt, migration)?;
        }
        stmt.execute([])?;
    }

    {
        let mut stmt = txn.prepare(
            r"
        INSERT INTO _migrations (id, name, ts, hash)
        VALUES ($1, $2, $3, $4)
        ",
        )?;
        stmt.execute((
            migration.id,
            migration.name.as_str(),
            migration_ts,
            migration.hash.as_str(),
        ))?;
    }

    Ok(())
}

/// Returns an error when `PRAGMA foreign_key_check` reports any violation in the transaction.
fn check_foreign_keys(txn: &rusqlite::Transaction) -> Result<(), Error> {
    let mut stmt = txn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    if rows.next()?.is_some() {
        return Err(Error::ConstraintViolation(
            "foreign key check failed".into(),
        ));
    }

    Ok(())
}

/// Reads the connection-local foreign key setting.
fn find_foreign_keys_enabled(conn: &rusqlite::Connection) -> Result<bool, Error> {
    let enabled: i64 = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    Ok(enabled == 1)
}

/// Requires foreign keys to be enabled before a marked migration changes the setting.
fn ensure_foreign_keys_enabled(conn: &rusqlite::Connection) -> Result<(), Error> {
    if find_foreign_keys_enabled(conn)? {
        Ok(())
    } else {
        Err(Error::Error(
            "foreign keys are not enabled on the migration connection".into(),
        ))
    }
}

/// Verifies the initial setting and disables foreign keys before the migration transaction.
fn disable_foreign_keys(conn: &rusqlite::Connection) -> Result<(), Error> {
    ensure_foreign_keys_enabled(conn)?;
    set_foreign_keys(conn, false)
}

/// Sets and verifies the connection-local foreign key setting.
fn set_foreign_keys(conn: &rusqlite::Connection, enabled: bool) -> Result<(), Error> {
    let value = if enabled { "ON" } else { "OFF" };
    conn.pragma_update(None, "foreign_keys", value)?;
    if find_foreign_keys_enabled(conn)? == enabled {
        Ok(())
    } else {
        Err(Error::Error(
            format!("PRAGMA foreign_keys = {value} did not change the setting").into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_migration(id: u32, content: &str) -> Migration {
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

    fn migration_rows(conn: &rusqlite::Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM _migrations", [], |row| row.get(0))
            .unwrap()
    }

    fn table_exists(conn: &rusqlite::Connection, table: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = $1",
            [table],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
            > 0
    }

    /// A following unmarked migration must still enforce immediate foreign key violations.
    fn assert_next_migration_uses_foreign_keys(conn: &mut rusqlite::Connection, id: u32) {
        let invalid = test_migration(id, "INSERT INTO child (parent_id) VALUES (999)");
        assert!(migrate(conn, vec![invalid], None).is_err());
        assert_eq!(migration_rows(conn), i64::from(id - 1));

        let valid = test_migration(id, "CREATE TABLE next_migration (id INTEGER)");
        migrate(conn, vec![valid], None).unwrap();
        assert!(find_foreign_keys_enabled(conn).unwrap());
    }

    #[test]
    fn marked_migration_rebuilds_a_parent_with_referencing_rows() {
        let mut conn = connection_with_references();
        let migration = test_migration(
            1,
            "-- foreign_keys = OFF\n\
             CREATE TABLE parent_new (id INTEGER PRIMARY KEY, value TEXT NOT NULL);\n\
             INSERT INTO parent_new (id, value) SELECT id, value FROM parent;\n\
             DROP TABLE parent;\n\
             ALTER TABLE parent_new RENAME TO parent;",
        );
        let expected_hash = migration.hash.clone();
        let original = migration.clone();

        migrate(&mut conn, vec![migration.clone()], None).unwrap();
        assert_eq!(migration, original);

        assert!(find_foreign_keys_enabled(&conn).unwrap());
        assert_eq!(
            conn.query_row("SELECT value FROM parent WHERE id = 1", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "kept"
        );
        assert_eq!(
            conn.query_row("SELECT parent_id FROM child WHERE id = 10", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT hash FROM _migrations WHERE id = 1", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            expected_hash
        );
        assert_next_migration_uses_foreign_keys(&mut conn, 2);
    }

    #[test]
    fn foreign_key_check_rolls_back_data_and_bookkeeping_then_restores() {
        let mut conn = connection_with_references();
        let migration = test_migration(
            1,
            "--foreign_keys=off\n\
             CREATE TABLE migration_data (id INTEGER);\n\
             INSERT INTO migration_data VALUES (1);\n\
             DELETE FROM parent WHERE id = 1;",
        );

        let err = migrate(&mut conn, vec![migration], None).unwrap_err();
        assert!(err.to_string().contains("foreign key check failed"));
        assert!(!table_exists(&conn, "migration_data"));
        assert_eq!(migration_rows(&conn), 0);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM parent", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(find_foreign_keys_enabled(&conn).unwrap());

        assert_next_migration_uses_foreign_keys(&mut conn, 1);
    }

    #[test]
    fn marked_migration_error_rolls_back_and_restores() {
        let mut conn = connection_with_references();
        let migration = test_migration(
            1,
            "-- foreign_keys = off\n\
             CREATE TABLE migration_data (id INTEGER);\n\
             THIS IS NOT VALID SQL;",
        );

        assert!(migrate(&mut conn, vec![migration], None).is_err());
        assert!(!table_exists(&conn, "migration_data"));
        assert_eq!(migration_rows(&conn), 0);
        assert!(find_foreign_keys_enabled(&conn).unwrap());

        assert_next_migration_uses_foreign_keys(&mut conn, 1);
    }

    #[test]
    fn marked_migration_rejects_transaction_control_and_rolls_back() {
        let statements = [
            "BEGIN",
            "COMMIT",
            "commit",
            "END",
            "ROLLBACK",
            "SAVEPOINT migration_sp",
            "RELEASE migration_sp",
        ];

        for statement in statements {
            let mut conn = connection_with_references();
            let migration = test_migration(
                1,
                &format!(
                    "-- foreign_keys = off\n\
                     CREATE TABLE must_not_run (id INTEGER);\n\
                     -- leading comment\n\
                     /* block comment */\n\
                     {statement};"
                ),
            );

            let err = migrate(&mut conn, vec![migration], None).unwrap_err();
            assert!(
                err.to_string().contains("transaction control"),
                "unexpected error for {statement}: {err}"
            );
            assert!(
                !table_exists(&conn, "must_not_run"),
                "statement: {statement}"
            );
            assert_eq!(migration_rows(&conn), 0, "statement: {statement}");
            assert!(find_foreign_keys_enabled(&conn).unwrap());
        }
    }

    #[test]
    fn marked_migration_allows_transaction_keywords_inside_other_statements() {
        let mut conn = connection_with_references();
        let migration = test_migration(
            1,
            "-- foreign_keys = off\n\
             -- COMMIT;\n\
             /* ROLLBACK; */\n\
             CREATE TABLE migration_data (value TEXT);\n\
             CREATE TABLE trigger_log (value TEXT);\n\
             CREATE TRIGGER migration_trigger AFTER INSERT ON migration_data\n\
             BEGIN\n\
               INSERT INTO trigger_log VALUES ('END');\n\
             END;\n\
             INSERT INTO migration_data \
             VALUES ('BEGIN COMMIT END ROLLBACK SAVEPOINT RELEASE');",
        );

        migrate(&mut conn, vec![migration], None).unwrap();

        assert_eq!(migration_rows(&conn), 1);
        assert_eq!(
            conn.query_row("SELECT value FROM trigger_log", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "END"
        );
        assert!(find_foreign_keys_enabled(&conn).unwrap());
    }

    #[test]
    fn marked_migration_failed_commit_rolls_back_and_restores() {
        let mut conn = connection_with_references();
        create_migrations_table(&conn).unwrap();
        let mut fail_commit = true;
        conn.commit_hook(Some(move || std::mem::take(&mut fail_commit)))
            .unwrap();
        let migration = test_migration(
            1,
            "-- foreign_keys = off\n\
             CREATE TABLE migration_data (id INTEGER);\n\
             INSERT INTO migration_data VALUES (1);",
        );

        assert!(migrate(&mut conn, vec![migration], None).is_err());
        conn.commit_hook(None::<fn() -> bool>).unwrap();
        assert!(!table_exists(&conn, "migration_data"));
        assert_eq!(migration_rows(&conn), 0);
        assert!(find_foreign_keys_enabled(&conn).unwrap());

        assert_next_migration_uses_foreign_keys(&mut conn, 1);
    }

    #[test]
    #[should_panic(expected = "failed to restore foreign keys after migration 1 migration_1")]
    fn failed_foreign_keys_restoration_is_fatal() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let mut conn = connection_with_references();
        conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Pragma {
                pragma_name,
                pragma_value: Some(value),
            } if pragma_name.eq_ignore_ascii_case("foreign_keys")
                && value.eq_ignore_ascii_case("on") =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }))
        .unwrap();

        let migration = test_migration(
            1,
            "-- foreign_keys = off\nCREATE TABLE committed_before_restore (id INTEGER)",
        );
        let _ = migrate(&mut conn, vec![migration], None);
    }

    #[test]
    fn unmarked_migration_uses_no_foreign_keys_pragma() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let pragma_calls = Arc::new(AtomicUsize::new(0));
        let calls = pragma_calls.clone();
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Pragma {
                    pragma_name: "foreign_keys",
                    ..
                }
            ) {
                calls.fetch_add(1, Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .unwrap();

        let migration = test_migration(
            1,
            "-- an ordinary comment\n-- foreign_keys = off\nCREATE TABLE unmarked (id INTEGER)",
        );
        migrate(&mut conn, vec![migration], None).unwrap();
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();

        assert_eq!(pragma_calls.load(Ordering::Relaxed), 0);
        assert!(table_exists(&conn, "unmarked"));
        assert!(find_foreign_keys_enabled(&conn).unwrap());
    }

    /// A NONE-mode file must be converted by the VACUUM, and a second run on the now
    /// incremental file must not rewrite it: the header change counter (offset 24) only moves
    /// when something actually writes the file.
    #[test]
    fn incremental_vacuum_conversion_rewrites_only_when_the_file_requires_it() {
        let path = std::env::temp_dir().join(format!("hiqlite-autovacuum-{}.db", Uuid::now_v7()));
        let change_counter = || -> u32 {
            let bytes = std::fs::read(&path).unwrap();
            u32::from_be_bytes(bytes[24..28].try_into().unwrap())
        };
        let mode = || -> i64 {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_query_value(None, "auto_vacuum", |row| row.get(0))
                .unwrap()
        };

        // an existing NONE-mode database, the shape files have before the conversion ran
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.execute("CREATE TABLE t (id INTEGER)", []).unwrap();
            conn.execute("INSERT INTO t VALUES (1)", []).unwrap();
        }
        assert_eq!(mode(), 0);

        // first run: the file is NONE-mode, so the VACUUM must convert it
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            convert_to_incremental_vacuum(&conn).unwrap();
        }
        assert_eq!(mode(), AUTO_VACUUM_INCREMENTAL);
        let after_conversion = change_counter();

        // second run: the file already matches, so nothing may be rewritten
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            convert_to_incremental_vacuum(&conn).unwrap();
        }
        assert_eq!(change_counter(), after_conversion);

        let _ = std::fs::remove_file(&path);
    }

    /// On a fresh database the pragma alone persists the mode with the first table write, so
    /// the startup check must see the desired mode and skip the VACUUM. This mirrors the real
    /// startup order, where `apply_pragmas` sets the pragma before the writer thread runs.
    #[test]
    fn fresh_database_needs_no_vacuum_for_incremental_mode() {
        let path =
            std::env::temp_dir().join(format!("hiqlite-autovacuum-fresh-{}.db", Uuid::now_v7()));
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_update(None, "page_size", 4096).unwrap();
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")
                .unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();

            // the writer thread's check sees the desired mode and returns without a VACUUM
            convert_to_incremental_vacuum(&conn).unwrap();
            conn.execute("CREATE TABLE t (id INTEGER)", []).unwrap();
        }

        let conn = rusqlite::Connection::open(&path).unwrap();
        let mode: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, AUTO_VACUUM_INCREMENTAL);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn snapshot_restore_reenforces_incremental_vacuum() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("hiqlite-restore-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let live_path = dir.join("live.db");
        let snapshot_path = dir.join("snapshot.db");
        let lock_path = dir.join("writer.lock");

        {
            let snapshot = rusqlite::Connection::open(&snapshot_path).unwrap();
            snapshot.pragma_update(None, "auto_vacuum", "NONE").unwrap();
            snapshot
                .execute(
                    "CREATE TABLE _metadata (key TEXT PRIMARY KEY, data BLOB NOT NULL)",
                    [],
                )
                .unwrap();
            persist_metadata(&snapshot, &StateMachineData::default()).unwrap();
            snapshot
                .execute("CREATE TABLE items (id INTEGER)", [])
                .unwrap();
        }

        let lock_file = std::fs::File::create(&lock_path).unwrap();
        let conn = rusqlite::Connection::open(&live_path).unwrap();
        let tx = spawn_writer(
            conn,
            8,
            lock_path.to_string_lossy().into_owned(),
            false,
            false,
            lock_file,
        );
        let (ack, rx) = oneshot::channel();
        tx.send_async(WriterRequest::SnapshotApply((
            snapshot_path.to_string_lossy().into_owned(),
            ack,
        )))
        .await
        .unwrap();
        rx.await.unwrap().unwrap();

        let (shutdown_ack, shutdown_rx) = oneshot::channel();
        tx.send_async(WriterRequest::Shutdown(shutdown_ack))
            .await
            .unwrap();
        shutdown_rx.await.unwrap().unwrap();

        let conn = rusqlite::Connection::open(&live_path).unwrap();
        let mode: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, AUTO_VACUUM_INCREMENTAL);
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        drop(conn);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_vacuum_does_not_rewrite_other_page_sizes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("hiqlite-autovacuum-page-size-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("database.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_update(None, "page_size", 8192).unwrap();
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")
                .unwrap();
            conn.execute("CREATE TABLE t (id INTEGER)", []).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        }

        let change_counter = || -> u32 {
            let bytes = std::fs::read(&path).unwrap();
            u32::from_be_bytes(bytes[24..28].try_into().unwrap())
        };
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let mode: i64 = conn
                .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
                .unwrap();
            let page_size: i64 = conn
                .pragma_query_value(None, "page_size", |row| row.get(0))
                .unwrap();
            assert_eq!(mode, AUTO_VACUUM_INCREMENTAL);
            assert_eq!(page_size, 8192);
        }
        let before = change_counter();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            convert_to_incremental_vacuum(&conn).unwrap();
        }
        assert_eq!(change_counter(), before);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_publication_is_atomic_and_retryable() {
        let path = std::env::temp_dir().join(format!("hiqlite-snapshot-{}.db", Uuid::now_v7()));
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE items (id INTEGER)", []).unwrap();
        assert!(
            vacuum_publish(&conn, &path, |_| Err(Error::new("backup metadata failed"))).is_err()
        );
        assert!(!path.exists());
        std::fs::create_dir(&path).unwrap();
        assert!(create_snapshot(&conn, &path).is_err());
        std::fs::remove_dir(&path).unwrap();
        create_snapshot(&conn, &path).unwrap();
        conn.execute("INSERT INTO items VALUES (1)", []).unwrap();
        create_snapshot(&conn, &path).unwrap();

        let snapshot = rusqlite::Connection::open(&path).unwrap();
        let count: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        drop(snapshot);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn migration_ts_is_deterministic() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        create_migrations_table(&conn).unwrap();

        let migration = Migration {
            id: 1,
            name: "test".to_string(),
            hash: "abc123".to_string(),
            content: b"CREATE TABLE test (id INTEGER NOT NULL PRIMARY KEY);".to_vec(),
        };

        let txn = conn.transaction().unwrap();
        apply_migration(txn, &migration, 42).unwrap();

        // ts must equal the raft log id, not the wall clock
        let (id, ts): (u32, i64) = conn
            .query_row("SELECT id, ts FROM _migrations WHERE id = 1", (), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(id, 1);
        assert_eq!(ts, 42);
    }

    #[test]
    fn migration_validation_gap_panics() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        create_migrations_table(&conn).unwrap();
        // mark migration 2 as applied, skipping 1 -> a gap means an inconsistent DB,
        // so this must panic, not return an error
        conn.execute(
            "INSERT INTO _migrations (id, name, ts, hash) VALUES (2, 'two', 0, 'h')",
            (),
        )
        .unwrap();

        let migrations = vec![Migration {
            id: 1,
            name: "one".to_string(),
            hash: "h1".to_string(),
            content: b"".to_vec(),
        }];
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = last_applied_migration(&conn, &migrations);
        }))
        .unwrap_err();
        let msg = err
            .downcast_ref::<String>()
            .map(|s| s.as_str())
            .or_else(|| err.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(msg.contains("order mismatch"));
    }

    #[test]
    fn failed_writer_shutdown_keeps_the_crash_marker() {
        let marker = std::env::temp_dir().join(format!("hiqlite-marker-{}", Uuid::now_v7()));
        let lock = std::fs::File::create_new(&marker).unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(
            finish_shutdown(
                conn,
                &StateMachineData::default(),
                lock,
                marker.to_str().unwrap()
            )
            .is_err()
        );
        assert!(marker.exists());
        std::fs::remove_file(marker).unwrap();
    }
}
