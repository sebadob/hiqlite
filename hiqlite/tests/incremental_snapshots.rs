//! Incremental snapshots must stay consistent with the live database and never block the writer,
//! in both rebuild modes: in place (the default) and on a fresh copy (`snapshot_in_place = false`).
//!
//! The node runs with a fast snapshot policy so Raft builds snapshots while the test keeps
//! writing.  The first build seeds a full copy, every later build rebuilds from its own
//! `_metadata` boundary plus the log window behind it - in place onto that same file, or on a fresh
//! copy published by an atomic rename.  The test exercises every log-entry kind - migration,
//! single execute, transaction (with a statement output feeding a later statement), and batch -
//! each with a failing sibling, then drives the rebuild chain to full coverage and restarts the
//! node: the state machine comes back from snapshot plus WAL tail alone and must equal the live
//! database of the first run.
//!
//! With the crate's `__test-double-snapshots` feature compiled in, the snapshot builder publishes
//! a classic `VACUUM INTO` twin next to every incremental rebuild and this test compares the user
//! data of both files content for content - a divergence fails the test.  The guarantee under test
//! is that identity of the user data, not of the file bytes: headers, ANALYZE stats and the
//! boundary row are pipeline details.  The test never touches the twin machinery; it just drives
//! the real snapshot path hard.

#![cfg(all(feature = "sqlite", feature = "macros"))]

// The `__test-double-snapshots` feature must be compiled in whenever this test runs: the crate then
// publishes a classic `VACUUM INTO` snapshot next to every incremental rebuild, and this test
// compares the user data of both files content for content.  Running this test without the feature
// skips that proof, so it must not run at all.
#[cfg(not(feature = "__test-double-snapshots"))]
compile_error!(
    "incremental_snapshots tests require the `__test-double-snapshots` feature so every \
    incremental snapshot is compared against a classic VACUUM INTO twin"
);

use hiqlite::macros::params;
use hiqlite::{Client, Node, NodeConfig, Param, SnapshotPolicy};
use std::time::Duration;
use tokio::time::sleep;

/// Total rows written before the test starts driving the chain.
const ROWS_ALL: i64 = 165;
/// Rows live above the statement ids so the transaction's `RETURNING` output, which is a `log`
/// id, can land in `rows` as a foreign key without ever colliding.
const ROWS_BASE: i64 = 1000;
/// Rows per burst while the test drives the rebuild chain forward.
const DRIVE_ROWS: i64 = 10;
/// Snapshot every this many log entries so several builds run during the test.
const SNAPSHOT_EVERY: u64 = 10;
/// Repeated rebuilds under flowing writes prove the chain keeps running while the node serves.
const MIN_REBUILDS: usize = 3;
/// A build must land well inside this window; polling keeps the test timing-tolerant.
const BUILD_TIMEOUT: Duration = Duration::from_secs(60);
/// A trigger re-arms only after the full threshold of fresh entries, so the chain needs driven
/// bursts; full coverage must land inside this window.
const DRIVE_TIMEOUT: Duration = Duration::from_secs(120);

/// The node's snapshots folder of one case dir: the incremental chain lives here, and with the
/// double-snapshots feature active the builder additionally publishes a classic `VACUUM INTO` twin
/// of the same boundary as `{name}-classic` next to each file.  The test compares the user data of
/// both.
fn snapshots_dir(case_dir: &str) -> String {
    format!("{case_dir}/state_machine/snapshots")
}

/// The tiny migrations dir this test applies through the real migration log entries.
#[derive(rust_embed::Embed)]
#[folder = "tests/migrations_incr/"]
struct Migrations;

/// Decodes a `_metadata` row exactly like the crate does: bincode-next legacy serde format.
fn decode_meta(bytes: &[u8]) -> MetaRow {
    bincode_next::serde::decode_from_slice::<MetaRow, _>(bytes, bincode_next::config::legacy())
        .map(|(meta, _)| meta)
        .expect("the boundary row decodes")
}

/// The shape of a `_metadata` row: the same field order the crate persists with, in openraft's
/// serde tuple forms.
#[derive(serde::Deserialize)]
struct MetaRow {
    last_applied_log_id: Option<LastApplied>,
    last_membership: StoredMembership,
    last_snapshot_id: Option<String>,
}

/// openraft serializes a `LogId` as the tuple `(leader_id, index)`.
type LastApplied = (LeaderId, u64);
/// openraft serializes a default `LeaderId` as the tuple `(term, leader_id)`.
type LeaderId = (u64, u64);
/// openraft serializes a `StoredMembership` as the tuple `(log_id, membership)`.
type StoredMembership = (Option<LastApplied>, Membership);
/// openraft's `Membership` is the tuple `(configs, nodes)`: the joint config sets and the node
/// info map keyed by node id.
type Membership = (
    Vec<std::collections::BTreeSet<u64>>,
    std::collections::BTreeMap<u64, MemberNode>,
);
/// A node is the tuple `(id, addr_raft, addr_api)`; the address strings carry their port.
type MemberNode = (u64, String, String);

fn fresh(case: &str) -> String {
    let dir = format!("../target/test_data/incremental_snapshots/{case}");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &str, port_api: u16) -> NodeConfig {
    let mut c = NodeConfig {
        node_id: 1,
        nodes: vec![Node {
            id: 1,
            addr_raft: format!("127.0.0.1:{}", port_api + 1),
            addr_api: format!("127.0.0.1:{port_api}"),
        }],
        data_dir: dir.to_string().into(),
        secret_raft: "SuperSecureSecret1337".to_string(),
        secret_api: "SuperSecureSecret1337".to_string(),
        ..Default::default()
    };
    c.raft_config.snapshot_policy = SnapshotPolicy::LogsSinceLast(SNAPSHOT_EVERY);
    #[cfg(any(feature = "s3", feature = "dashboard"))]
    {
        c.enc_keys.enc_key_active = "k1".into();
        c.enc_keys.enc_keys = vec![("k1".into(), vec![7u8; 32])];
    }
    c
}

/// The UUID-named snapshot files of the node's snapshots dir, sorted.
fn snapshot_files(dir: &str) -> Vec<String> {
    let mut found = Vec::new();
    if let Ok(list) = std::fs::read_dir(snapshots_dir(dir)) {
        for entry in list.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if uuid::Uuid::parse_str(&name).is_ok() {
                found.push(name);
            }
        }
    }
    found.sort();
    found
}

/// The latest snapshot file of a case dir: the highest UUID-named file, waited for until it exists.
/// In place mode holds exactly one snapshot file by invariant, so `max_files` is 1 there; a
/// fresh-copy rebuild briefly holds the superseded source beside the new file until the cleanup
/// reaps it, so that mode allows 2. More than `max_files` fails the test with the dir contents.
async fn latest_snapshot(dir: &str, max_files: usize) -> String {
    let snap_dir = snapshots_dir(dir);
    let start = std::time::Instant::now();
    loop {
        let mut found = snapshot_files(dir);
        if !found.is_empty() && found.len() <= max_files {
            return found.pop().unwrap();
        }
        assert!(
            found.is_empty(),
            "there must never be more than {max_files} snapshot file(s), found: {found:?}"
        );
        assert!(
            start.elapsed() < BUILD_TIMEOUT,
            "no snapshot appeared in {snap_dir} within {BUILD_TIMEOUT:?}"
        );
        sleep(Duration::from_millis(200)).await;
    }
}

fn open_snapshot(dir: &str, name: &str) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        format!("{}/{}", snapshots_dir(dir), name),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("the published snapshot file opens read-only")
}

/// `(rows, sum, boundary_index)` of the snapshot file.  A rebuild publishes atomically, so any
/// read sees a complete, consistent file with its own stamped boundary.
fn snapshot_state(dir: &str, name: &str) -> (i64, i64, u64) {
    let conn = open_snapshot(dir, name);
    let (rows, sum): (i64, i64) = conn
        .query_row("SELECT count(*) AS c, sum(id) AS s FROM rows", (), |r| {
            Ok((r.get("c")?, r.get("s")?))
        })
        .expect("the snapshot carries the rows table");
    let bytes: Vec<u8> = conn
        .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |r| {
            r.get(0)
        })
        .expect("the snapshot carries its boundary row");
    drop(conn);
    let meta = decode_meta(&bytes);
    assert_eq!(
        meta.last_snapshot_id.as_deref(),
        Some(name),
        "the snapshot's metadata names its own file as its snapshot id"
    );
    let boundary_index = meta
        .last_applied_log_id
        .expect("a published snapshot carries a boundary")
        .1;
    // The membership travels with the boundary: a single-node cluster's own voter set.
    let voters = &meta.last_membership.1.1;
    assert_eq!(
        voters.len(),
        1,
        "the boundary membership knows the cluster's node"
    );
    let rows_u64 = u64::try_from(rows).expect("a row count is never negative");
    assert!(
        boundary_index >= rows_u64,
        "the boundary covers every row the file holds: {boundary_index} < {rows}"
    );
    (rows, sum, boundary_index)
}

/// Dumps every table of user data a snapshot file holds: all tables except SQLite's own and the
/// `_metadata` bookkeeping table, each table's rows sorted, so two files holding the same user
/// data dump identically.  The guarantee under test is content identity of the user data - file
/// headers, ANALYZE stats and the boundary row are pipeline details and may differ.
#[cfg(feature = "__test-double-snapshots")]
fn user_data_dump(path: &str) -> Vec<(String, Vec<Vec<String>>)> {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("the snapshot file opens read-only");

    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name != '_metadata' ORDER BY name",
        )
        .expect("the table listing prepares")
        .query_map([], |row| row.get(0))
        .expect("the table listing runs")
        .map(|name| name.expect("table names are strings"))
        .collect();

    let mut dump = Vec::with_capacity(names.len());
    for table in &names {
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM \"{table}\""))
            .expect("every user table selects");
        let column_count = stmt.column_count();
        let mut cells: Vec<Vec<String>> = stmt
            .query_map([], |row| {
                let mut cells = Vec::with_capacity(column_count);
                for i in 0..column_count {
                    cells.push(format!("{:?}", row.get::<_, rusqlite::types::Value>(i)?));
                }
                Ok(cells)
            })
            .expect("the table rows iterate")
            .map(|cell| cell.expect("cells decode"))
            .collect();
        // Sorted, so the dump depends on the data alone and not on the scan order.
        cells.sort();
        dump.push((table.clone(), cells));
    }
    dump
}

/// `(count, sum)` of a table, from the snapshot file and from the live database.
async fn table_state(
    client: &Client,
    dir: &str,
    name: &str,
    table: &str,
) -> Result<(i64, i64, i64, i64), hiqlite::Error> {
    let sql = format!("SELECT count(*) AS c, sum(id) AS s FROM {table}");
    let conn = open_snapshot(dir, name);
    let snap: (i64, i64) = conn
        .query_row(sql.as_str(), (), |r| Ok((r.get("c")?, r.get("s")?)))
        .map_err(|err| hiqlite::Error::Error(err.to_string().into()))?;
    drop(conn);
    let mut row = client.query_raw_one(sql.clone(), Vec::new()).await?;
    let live: (i64, i64) = (row.get("c"), row.get("s"));
    Ok((snap.0, snap.1, live.0, live.1))
}

/// Drives the full rebuild chain for one build mode: the classic seed, every entry kind with a
/// failing sibling, repeated rebuilds under load, a quiesced closer, the twin comparison, and a
/// restart that must come back equal. `max_files` is 1 in place mode and 2 in fresh-copy mode,
/// where a superseded source briefly lives beside the new file until the cleanup reaps it.
async fn drive_rebuild_chain(case: &str, in_place: bool, port: u16) {
    let dir = fresh(case);
    let max_files = if in_place { 1 } else { 2 };

    let client = hiqlite::start_node(config(&dir, port))
        .await
        .expect("node starts");
    client.wait_until_healthy_db().await;

    client
        .execute("CREATE TABLE rows (id INTEGER PRIMARY KEY)", Vec::new())
        .await
        .unwrap();
    client
        .execute(
            "CREATE TABLE log (id INTEGER PRIMARY KEY, kind TEXT)",
            Vec::new(),
        )
        .await
        .unwrap();

    // A real migration log entry: the replay path must create the tables and keep its
    // bookkeeping row, just like the live writer.
    client.migrate::<Migrations>().await.unwrap();
    client
        .execute(
            "INSERT INTO parent VALUES ($1, $2, $3)",
            params!(1, "migrated", "the migration created this table"),
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO child VALUES ($1, $2, $3)",
            params!(1, 1, "fk row from the migration"),
        )
        .await
        .unwrap();

    // Every entry kind, each with a failing sibling that must leave zero trace on the log and on
    // every snapshot built from it.
    client
        .execute(
            "INSERT INTO log VALUES ($1, $2)",
            vec![Param::from(1), Param::from("exec")],
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO parent VALUES ($1, $2, $3)",
            params!(2, "exec", None::<Option<String>>),
        )
        .await
        .unwrap();
    assert!(
        client
            .execute("INSERT INTO missing_table VALUES (1)", Vec::new())
            .await
            .is_err(),
        "a failing execute answers an error"
    );
    assert!(
        client
            .execute(
                "INSERT INTO child VALUES ($1, $2, $3)",
                params!(2, 99, "parent 99 does not exist"),
            )
            .await
            .is_err(),
        "a foreign key violating execute answers an error and leaves no trace"
    );

    // A transaction whose second statement consumes the first one's `RETURNING` output: the
    // replay must bind the same value.
    let res = client
        .txn([
            (
                "INSERT INTO log VALUES (11, 'txn_a') RETURNING id",
                params!(),
            ),
            (
                "INSERT INTO log VALUES ($1, 'txn_b')",
                params!("11" /* placeholder */),
            ),
        ])
        .await;
    assert!(res.is_err(), "the transaction is rejected at the leader");
    // The same transaction in its legal shape: the StmtOutput param fed by the first statement.
    let res = client
        .txn([
            (
                "INSERT INTO log VALUES (12, 'txn_a') RETURNING id",
                params!(),
            ),
            (
                "INSERT INTO child VALUES ($1, 1, $2)",
                params!(
                    hiqlite::Param::StmtOutputIndexed(0, 0),
                    "row fed by the statement output"
                ),
            ),
        ])
        .await
        .unwrap();
    assert!(
        res[1].is_ok(),
        "the statement output binds on the live path"
    );

    // The ExecuteReturning entry kind: a RETURNING write whose rows the client reads back.  The
    // writer steps it through all of its rows, and the replay must land every one - the single-row
    // form, the multi-row form, and a failing sibling that must leave no trace anywhere.
    client
        .execute(
            "CREATE TABLE ret (id INTEGER PRIMARY KEY, tag TEXT)",
            Vec::new(),
        )
        .await
        .unwrap();
    let mut returned = client
        .execute_returning(
            "INSERT INTO ret VALUES ($1, $2) RETURNING id, tag",
            params!(1, "ret_one"),
        )
        .await
        .unwrap();
    assert_eq!(
        returned.len(),
        1,
        "the single-row returning write answers exactly one row"
    );
    let mut ret_row = returned.swap_remove(0).expect("the returned row is ok");
    let ret_id: i64 = ret_row.get("id");
    assert_eq!(ret_id, 1, "the returned row carries the inserted id");

    client
        .execute("INSERT INTO ret VALUES ($1, $2)", params!(2, "ret_seed_a"))
        .await
        .unwrap();
    client
        .execute("INSERT INTO ret VALUES ($1, $2)", params!(3, "ret_seed_b"))
        .await
        .unwrap();
    // The multi-row form: every source row is inserted and every inserted row comes back, so a
    // replay that steps only once would land a fraction of them.
    let multi = client
        .execute_returning(
            "INSERT INTO ret SELECT id + 10, tag FROM ret WHERE id < 4 RETURNING id, tag",
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        multi.len(),
        3,
        "the multi-row returning write answers every inserted row"
    );

    // A statement-output param fed by a RETURNING statement inside a transaction, landing on the
    // ret table: the replay's StmtIndex binding must produce the same value on both files.
    let res = client
        .txn([
            (
                "INSERT INTO ret VALUES ($1, $2) RETURNING id, tag",
                params!(4, "ret_stmt_src"),
            ),
            (
                "INSERT INTO ret VALUES ($1, $2)",
                params!(5, hiqlite::Param::StmtOutputIndexed(0, 1)),
            ),
        ])
        .await
        .unwrap();
    assert!(
        res[1].is_ok(),
        "the statement output binds inside a transaction on the live path"
    );

    // A failing returning write: `execute_returning` reports every row as its own result, so the
    // FK violation sits in the row slot of an Ok answer - and no trace lands in any table.
    let mut failing = client
        .execute_returning(
            "INSERT INTO child VALUES ($1, 99, $2) RETURNING id",
            params!(3, "fk violation returning"),
        )
        .await
        .expect("the failing returning write answers, with its error in the row slot");
    assert_eq!(
        failing.len(),
        1,
        "the failing write answers exactly one row slot"
    );
    assert!(
        failing.swap_remove(0).is_err(),
        "the FK violation is that slot's error"
    );

    // A failing transaction: whole-transaction rollback, zero trace.
    let res = client
        .txn([
            ("INSERT INTO log VALUES (21, 'txn_x')", params!()),
            (
                "INSERT INTO child VALUES (21, 99, 'fk violation')",
                params!(),
            ),
        ])
        .await;
    assert!(res.is_err(), "a failing transaction answers a single Err");

    // A batch applies as one transaction: all statements land, or none.
    client
        .batch(
            "INSERT INTO log VALUES (31, 'batch_a'); \
            INSERT INTO parent VALUES (3, 'batch', NULL); \
            INSERT INTO child VALUES (3, 3, 'batch fk row');",
        )
        .await
        .unwrap();
    assert!(
        client
            .batch(
                "INSERT INTO parent VALUES (4, 'batch_x', NULL); \
                INSERT INTO child VALUES (4, 99, 'fk violation');",
            )
            .await
            .is_err(),
        "a batch with an FK-violating statement answers a single Err"
    );

    // The FK-violating batch did reach the leader and took its place on the Raft log: the client
    // proposes every batch as it comes, with no probe in front of it.  What keeps its rows out is
    // the apply-time rollback - one transaction per batch on every node - so a failing statement
    // drops the whole batch on the live database and in every snapshot rebuilt from the same log.
    // The `log` table queried below therefore holds exactly the successful statements.
    let rows = client
        .query_raw("SELECT id FROM log ORDER BY id ASC", Vec::new())
        .await
        .unwrap();
    let ids: Vec<i64> = rows.into_iter().map(|mut r| r.get("id")).collect();
    assert_eq!(
        ids,
        vec![1, 12, 31],
        "the failing entries left zero trace on the log"
    );
    let mut row = client
        .query_raw_one("SELECT count(*) AS c FROM parent WHERE id = 4", Vec::new())
        .await
        .unwrap();
    let parent4: i64 = row.get("c");
    assert_eq!(
        parent4, 0,
        "no half-applied batch row exists on the parent table"
    );

    // All rows, far past the snapshot policy, while the node serves every request.  The policy
    // triggers builds while they flow.
    let mut written = 0;
    for i in 0..ROWS_ALL {
        client
            .execute(
                "INSERT INTO rows (id) VALUES ($1)",
                vec![Param::from(ROWS_BASE + i)],
            )
            .await
            .unwrap();
        written += 1;
    }

    // First build: there is no snapshot yet, so the classic procedure seeds one; later builds
    // rebuild from its boundary - onto that same file in place, or onto a fresh copy of it.
    let name = latest_snapshot(&dir, max_files).await;
    let (rows, sum) = {
        let (rows, sum, _) = snapshot_state(&dir, &name);
        (rows, sum)
    };
    assert!(
        rows > 0,
        "the seeded snapshot holds the writes at its boundary"
    );
    assert!(sum > 0);

    // Watch the chain rebuild repeatedly while the log keeps flowing: every boundary climb is one
    // completed rebuild, and with a snapshot every few entries the climbs arrive about a second
    // apart.  The writer stays fully responsive throughout - the inserts below land while the
    // chain rebuilds.
    let mut last_boundary = snapshot_state(&dir, &name).2;
    let mut rebuilds = 0usize;
    let watch = std::time::Instant::now();
    while rebuilds < MIN_REBUILDS {
        let name = latest_snapshot(&dir, max_files).await;
        let (_, _, boundary) = snapshot_state(&dir, &name);
        if boundary > last_boundary {
            rebuilds += 1;
            last_boundary = boundary;
        }
        assert!(
            watch.elapsed() < BUILD_TIMEOUT,
            "the chain went silent before it rebuilt a few times: {rebuilds} climbs"
        );
        client
            .execute(
                "INSERT INTO rows (id) VALUES ($1)",
                vec![Param::from(ROWS_BASE + written)],
            )
            .await
            .unwrap();
        written += 1;
        sleep(Duration::from_millis(100)).await;
    }

    // Drive the chain under flowing writes: a snapshot trigger re-arms on a full threshold of
    // fresh committed entries, so continued writes are what pull the chain along - exactly what a
    // busy node does naturally.  One rebuild during this phase is the proof that the chain moves
    // under load; the closer below then captures one fully quiesced state for the comparison.
    let start = std::time::Instant::now();
    let mut drove = 0usize;
    loop {
        let name = latest_snapshot(&dir, max_files).await;
        if in_place {
            assert_eq!(
                name,
                latest_snapshot(&dir, max_files).await,
                "an in-place rebuild must grow the existing file, not publish a new one"
            );
        }
        let state = snapshot_state(&dir, &name);
        if state.2 > last_boundary {
            drove += 1;
            last_boundary = state.2;
        }
        // One rebuild during the drive phase is the minimum proof that the chain moves under the
        // driven writes; the closer below then captures the quiesced state the checks read.
        if written - state.0 <= SNAPSHOT_EVERY.cast_signed() && drove >= 1 {
            break;
        }
        assert!(
            state.0 < written,
            "a snapshot never leads the live database: {} > {written}",
            state.0
        );
        assert!(
            start.elapsed() < DRIVE_TIMEOUT,
            "the driven rebuild chain never converged: {} of {written}",
            state.0
        );
        // Keep the log moving: every fresh burst re-arms the policy and pulls the chain along.
        for i in written..(written + DRIVE_ROWS) {
            client
                .execute(
                    "INSERT INTO rows (id) VALUES ($1)",
                    vec![Param::from(ROWS_BASE + i)],
                )
                .await
                .unwrap();
        }
        written += DRIVE_ROWS;
        sleep(Duration::from_millis(200)).await;
    }

    // The comparison needs both files at one boundary, and a boundary only freezes at the applied
    // position while nothing is in flight: stop writing, then pull the chain along one dead-slow
    // entry at a time - each fully applied before the next is proposed.  A build re-arms on a full
    // threshold of fresh entries, and the build it triggers reads the applied tail through the
    // writer's queue, behind every entry committed before it: with the tail quiesced, its ack
    // stamps the true last entry, and the twin vacuumed right after carries the same position.
    // When the chain covers every written row, both files describe one state.
    let mut covered = false;
    while !covered {
        assert!(
            start.elapsed() < DRIVE_TIMEOUT,
            "the quiesced closer never reached full coverage: {written} rows written"
        );
        let id = ROWS_BASE + written;
        client
            .execute("INSERT INTO rows (id) VALUES ($1)", vec![Param::from(id)])
            .await
            .unwrap();
        written += 1;

        // Every entry applies before the next one is proposed.
        let apply_deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut row = client
                .query_raw_one("SELECT count(*) AS c FROM rows", Vec::new())
                .await
                .unwrap();
            let live_count: i64 = row.get("c");
            if live_count == written {
                break;
            }
            assert!(
                apply_deadline.elapsed() < Duration::from_secs(10),
                "the closer's write never applied"
            );
            sleep(Duration::from_millis(20)).await;
        }

        // A pending build gets its window: with the tail quiesced it stamps exactly this position.
        // No advance within the window means no build is pending - pull the next entry and re-arm.
        let poll_deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let name = latest_snapshot(&dir, max_files).await;
            let state = snapshot_state(&dir, &name);
            if state.2 > last_boundary {
                last_boundary = state.2;
                covered = state.0 >= written;
                break;
            }
            if poll_deadline.elapsed() >= Duration::from_secs(2) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    // Prefix equality: everything the snapshot holds is exactly the live database's content up
    // to its boundary.  At full coverage the tables must agree in count and content for
    // every entry kind: rows, the migration tables, and the statement log.
    let mut row = client
        .query_raw_one("SELECT count(*) AS c FROM rows", Vec::new())
        .await
        .unwrap();
    let live_rows: i64 = row.get("c");
    assert_eq!(
        live_rows, written,
        "every driven write landed in the live database"
    );

    let name = latest_snapshot(&dir, max_files).await;
    let conn = open_snapshot(&dir, &name);
    let max_id: i64 = conn
        .query_row("SELECT max(id) FROM rows", (), |r| r.get(0))
        .unwrap();
    let mut row = client
        .query_raw_one(
            "SELECT count(*) AS c, sum(id) AS s FROM rows WHERE id <= $1",
            vec![Param::from(max_id)],
        )
        .await
        .unwrap();
    let live_prefix_rows: i64 = row.get("c");
    let live_prefix_sum: i64 = row.get("s");
    let (snap_rows, snap_sum, _) = snapshot_state(&dir, &name);
    assert_eq!(
        live_prefix_rows, snap_rows,
        "the snapshot is exactly the live content up to its boundary"
    );
    assert_eq!(
        live_prefix_sum, snap_sum,
        "the snapshot content is prefix-equal"
    );

    let (log_snap, log_snap_sum, log_live, log_live_sum) =
        table_state(&client, &dir, &name, "log").await.unwrap();
    assert_eq!(
        (log_snap, log_snap_sum),
        (log_live, log_live_sum),
        "execute, transaction and batch entries replay to the identical log table"
    );
    assert_eq!(
        log_live, 3,
        "exactly the successful statements are on the log"
    );

    let (par_snap, par_snap_sum, par_live, par_live_sum) =
        table_state(&client, &dir, &name, "parent").await.unwrap();
    assert_eq!(
        (par_snap, par_snap_sum),
        (par_live, par_live_sum),
        "the migration table and every write into it replay identically"
    );
    assert_eq!(par_live, 3, "only the successful parent rows exist");

    let (chi_snap, chi_snap_sum, chi_live, chi_live_sum) =
        table_state(&client, &dir, &name, "child").await.unwrap();
    assert_eq!(
        (chi_snap, chi_snap_sum),
        (chi_live, chi_live_sum),
        "the FK table replays identically, statement outputs included"
    );
    assert_eq!(
        chi_live, 3,
        "no FK-violating row ever landed on the child table"
    );

    let (ret_snap, ret_snap_sum, ret_live, ret_live_sum) =
        table_state(&client, &dir, &name, "ret").await.unwrap();
    assert_eq!(
        (ret_snap, ret_snap_sum),
        (ret_live, ret_live_sum),
        "the returning entries replay to the identical ret table"
    );
    assert_eq!(
        (ret_live, ret_live_sum),
        (8, 51),
        "every returned row landed exactly once, statement output included"
    );

    // The snapshot also carries the migration bookkeeping table a replay must have created.
    let applied: i64 = conn
        .query_row("SELECT count(ts) FROM _migrations", (), |r| r.get(0))
        .unwrap();
    assert_eq!(applied, 1, "the replay recorded the migration");
    drop(conn);

    // A final write proves the writer never blocked behind the builds.
    client
        .execute(
            "INSERT INTO rows (id) VALUES ($1)",
            vec![Param::from(ROWS_BASE + written)],
        )
        .await
        .unwrap();
    let mut row = client
        .query_raw_one("SELECT count(*) AS c FROM rows", Vec::new())
        .await
        .unwrap();
    let live_rows: i64 = row.get("c");
    assert_eq!(
        live_rows,
        written + 1,
        "the final write lands on the live database"
    );

    // Every publish reaps the folder once its new file is leased: with the writes stopped and the
    // closer landed, exactly one snapshot file and exactly one classic twin remain - the superseded
    // snapshots and their twins are gone.
    let files = snapshot_files(&dir);
    assert_eq!(
        files.len(),
        1,
        "exactly one snapshot file survives the chain: {files:?}"
    );
    #[cfg(feature = "__test-double-snapshots")]
    {
        let twins: Vec<String> = std::fs::read_dir(snapshots_dir(&dir))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with("-classic"))
            .collect();
        assert_eq!(
            twins.len(),
            1,
            "superseded classic twins are reaped with their snapshots"
        );

        // The double-snapshots proof: the writes have stopped and the closer landed one fully
        // quiesced build - the twin vacuumed right after it carries exactly the incremental
        // boundary, and the user data of both files must be identical.
        let name = latest_snapshot(&dir, 1).await;
        let twin_path = format!("{}/{}", snapshots_dir(&dir), name);
        let classic_path = format!("{}/{}-classic", snapshots_dir(&dir), name);
        assert!(
            std::path::Path::new(&classic_path).exists(),
            "the builder publishes the classic twin snapshot alongside the incremental chain"
        );

        let classic = rusqlite::Connection::open_with_flags(
            &classic_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("the classic twin opens read-only");
        let classic_rows: i64 = classic
            .query_row("SELECT count(*) AS c FROM rows", (), |r| r.get("c"))
            .unwrap();
        let classic_sum: i64 = classic
            .query_row("SELECT sum(id) AS s FROM rows", (), |r| r.get("s"))
            .unwrap();
        let classic_log: i64 = classic
            .query_row("SELECT count(*) AS c FROM log", (), |r| r.get("c"))
            .unwrap();
        let classic_parent: i64 = classic
            .query_row("SELECT count(*) AS c FROM parent", (), |r| r.get("c"))
            .unwrap();
        let classic_child: i64 = classic
            .query_row("SELECT count(*) AS c FROM child", (), |r| r.get("c"))
            .unwrap();
        let classic_meta: Vec<u8> = classic
            .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |r| {
                r.get(0)
            })
            .unwrap();
        drop(classic);
        let mut classic_meta = decode_meta(&classic_meta);
        let twin_conn = rusqlite::Connection::open_with_flags(
            &twin_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("the incremental chain opens read-only");
        let twin_bytes: Vec<u8> = twin_conn
            .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |r| {
                r.get(0)
            })
            .unwrap();
        drop(twin_conn);
        let twin_meta = decode_meta(&twin_bytes);
        // The twin publishes right after the build; with the tail quiesced it carries exactly the
        // incremental boundary - wait out its vacuum instead of racing it.
        let catch_up = std::time::Instant::now();
        while classic_meta.last_applied_log_id < twin_meta.last_applied_log_id {
            assert!(
                catch_up.elapsed() < Duration::from_secs(10),
                "the twin never caught up to the incremental boundary"
            );
            sleep(Duration::from_millis(50)).await;
            let classic_conn = rusqlite::Connection::open_with_flags(
                &classic_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .expect("the classic twin opens read-only");
            let bytes: Vec<u8> = classic_conn
                .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |r| {
                    r.get(0)
                })
                .unwrap();
            drop(classic_conn);
            classic_meta = decode_meta(&bytes);
        }
        assert_eq!(
            classic_meta.last_applied_log_id, twin_meta.last_applied_log_id,
            "the classic twin and the incremental chain share the same boundary"
        );

        let (rows, sum, _) = snapshot_state(&dir, &name);
        assert_eq!(classic_rows, rows, "the classic twin holds the same rows");
        assert_eq!(classic_sum, sum, "the classic twin's row content matches");
        assert_eq!(classic_log, 3);
        assert_eq!(classic_parent, 3);
        assert_eq!(classic_child, 3);

        // The proof of the feature: every table of user data, row for row and cell for cell, is
        // identical between the incrementally rebuilt snapshot and the classic twin. File headers,
        // ANALYZE stats and the boundary row are pipeline details and may differ - the user data
        // must not.
        assert_eq!(
            user_data_dump(&classic_path),
            user_data_dump(&twin_path),
            "the incrementally rebuilt snapshot and the classic twin hold identical user data"
        );
    }

    client.shutdown().await.unwrap();

    // The final proof: restart the node.  Its state machine comes back from the snapshot plus
    // the WAL tail alone - no live file is copied, no connection is touched by hand - and must
    // equal what the first run's live database held.
    let client = hiqlite::start_node(config(&dir, port))
        .await
        .expect("the node restarts from its snapshot and log");
    client.wait_until_healthy_db().await;

    let mut row = client
        .query_raw_one("SELECT count(*) AS c, sum(id) AS s FROM rows", Vec::new())
        .await
        .unwrap();
    let rows: i64 = row.get("c");
    let sum: i64 = row.get("s");
    assert_eq!(
        rows,
        written + 1,
        "the restart holds every row of the first run"
    );
    assert!(sum > 0);

    let mut row = client
        .query_raw_one("SELECT count(*) AS c FROM log", Vec::new())
        .await
        .unwrap();
    let log_rows: i64 = row.get("c");
    assert_eq!(
        log_rows, 3,
        "the restart's log table matches the successful statements"
    );

    let mut row = client
        .query_raw_one("SELECT count(*) AS c FROM parent", Vec::new())
        .await
        .unwrap();
    let par_rows: i64 = row.get("c");
    assert_eq!(par_rows, 3, "the restart's migration table matches");

    let mut row = client
        .query_raw_one("SELECT count(*) AS c FROM child", Vec::new())
        .await
        .unwrap();
    let chi_rows: i64 = row.get("c");
    assert_eq!(chi_rows, 3, "the restart's FK table matches");

    client.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incremental_snapshots_rebuild_in_place_stay_consistent() {
    drive_rebuild_chain("in_place", true, 36181).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incremental_snapshots_rebuild_fresh_copy_stay_consistent() {
    drive_rebuild_chain("fresh_copy", false, 36191).await;
}

/// The classic seed must name itself. A node that goes quiet right after its first build keeps a
/// seed file whose `_metadata` carries its own name as its snapshot id - never another file's. The
/// threshold is high enough that exactly one build fits in the writes below: the seed lands partway
/// through them and the leftovers stay under the re-arm threshold, so no in-place rebuild has run
/// to restamp the file before the check reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn classic_seed_snapshot_names_itself() {
    const SEED_EVERY: i64 = 20;
    // Ports disjoint from every other suite in the tree, and from the two drive cases above that
    // run beside this one.
    let port = 36401;
    let dir = fresh("classic_seed");

    let mut config = config(&dir, port);
    config.raft_config.snapshot_policy = SnapshotPolicy::LogsSinceLast(
        u64::try_from(SEED_EVERY).expect("the seed threshold is positive"),
    );
    let client = hiqlite::start_node(config).await.expect("node starts");
    client.wait_until_healthy_db().await;

    client
        .execute("CREATE TABLE rows (id INTEGER PRIMARY KEY)", Vec::new())
        .await
        .unwrap();
    for i in 0..SEED_EVERY + 5 {
        client
            .execute("INSERT INTO rows (id) VALUES ($1)", vec![Param::from(i)])
            .await
            .unwrap();
    }

    // `snapshot_state` asserts the file's `_metadata` names its own file as its snapshot id, plus
    // the boundary and single-voter sanity of the seed.
    let name = latest_snapshot(&dir, 1).await;
    snapshot_state(&dir, &name);

    client.shutdown().await.unwrap();
}
