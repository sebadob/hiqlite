//! Incremental snapshots must build in place, stay consistent with the live database, and never
//! block the writer.
//!
//! The node runs with a fast snapshot policy so Raft builds snapshots while the test keeps
//! writing.  The first build seeds a full copy, every later build rebuilds that same file in
//! place from its own `_metadata` boundary plus the log window behind it.  The test exercises
//! every log-entry kind - migration, single execute, transaction (with a statement output
//! feeding a later statement), and batch - each with a failing sibling, then drives the rebuild
//! chain to full coverage and restarts the node: the state machine comes back from snapshot
//! plus WAL tail alone and must equal the live database of the first run.
//!
//! With the crate's `__test-double-snapshots` feature compiled in, the snapshot builder itself
//! publishes a classic `VACUUM INTO` snapshot next to every incremental rebuild and compares
//! both files byte by byte - a divergence panics inside the crate.  The test never touches that
//! machinery; it just drives the real snapshot path hard.

#![cfg(all(feature = "sqlite", feature = "macros"))]

// The `__test-double-snapshots` feature must be compiled in whenever this test runs: the crate
// then publishes a classic `VACUUM INTO` snapshot next to every incremental rebuild and compares
// both files byte by byte inside the snapshot builder, panicking on any divergence.  Running
// this test without the feature skips that proof, so it must not run at all.
#[cfg(not(feature = "__test-double-snapshots"))]
compile_error!(
    "incremental_snapshots tests require the `__test-double-snapshots` feature so the crate \
    compares every incremental snapshot against a classic VACUUM INTO snapshot"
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
/// A build must land well inside this window; polling keeps the test timing-tolerant.
const BUILD_TIMEOUT: Duration = Duration::from_secs(60);
/// A trigger re-arms only after the full threshold of fresh entries, so the chain needs driven
/// bursts; full coverage must land inside this window.
const DRIVE_TIMEOUT: Duration = Duration::from_secs(120);

/// With the double-snapshots feature active, the canonical chain is the incremental chain in
/// this side folder; every tick the builder also publishes a classic `VACUUM INTO` snapshot of
/// the same boundary as `{name}-classic` next to it.  The test compares both files.
#[cfg(feature = "__test-double-snapshots")]
const CHAIN_DIR: &str =
    "../target/test_data/incremental_snapshots/in_place/state_machine/snapshots_twin";
#[cfg(not(feature = "__test-double-snapshots"))]
const CHAIN_DIR: &str =
    "../target/test_data/incremental_snapshots/in_place/state_machine/snapshots";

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

/// The single snapshot file in the node's snapshots dir: exactly one UUID-named file, by
/// invariant. Panics with the dir contents once the build window is over.
async fn single_snapshot(dir: &str) -> String {
    let _ = dir;
    let snap_dir = CHAIN_DIR.to_string();
    let start = std::time::Instant::now();
    loop {
        let mut found = Vec::new();
        if let Ok(list) = std::fs::read_dir(&snap_dir) {
            for entry in list.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if uuid::Uuid::parse_str(&name).is_ok() {
                    found.push(name);
                }
            }
        }
        // The `{name}-classic` files are the builder's twin publishes, not chain files.
        #[cfg(feature = "__test-double-snapshots")]
        found.retain(|name| !name.ends_with("-classic"));
        if found.len() == 1 {
            return found.pop().unwrap();
        }
        assert_eq!(
            found.is_empty(),
            true,
            "there must never be more than one snapshot file, found: {found:?}"
        );
        assert!(
            start.elapsed() < BUILD_TIMEOUT,
            "no snapshot appeared in {snap_dir} within {BUILD_TIMEOUT:?}"
        );
        sleep(Duration::from_millis(200)).await;
    }
}

fn open_snapshot(dir: &str, name: &str) -> rusqlite::Connection {
    let _ = dir;
    rusqlite::Connection::open_with_flags(
        format!("{CHAIN_DIR}/{name}"),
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
    assert!(
        boundary_index >= rows as u64,
        "the boundary covers every row the file holds: {} < {rows}",
        boundary_index
    );
    (rows, sum, boundary_index)
}

/// SHA-256 of a snapshot file with its 4-byte change counter (header bytes 24..28) zeroed:
/// the counter is the only random field in an otherwise fully content-determined vacuumed file.
#[cfg(feature = "__test-double-snapshots")]
fn content_hash(path: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut bytes = std::fs::read(path).expect("the snapshot file is readable for hashing");
    assert_eq!(&bytes[0..16], b"SQLite format 3\0");
    bytes[24..28].fill(0);
    hex::encode(Sha256::digest(bytes))
}

/// Brings the classic twin publish to the incremental file's byte shape: each snapshot's
/// `_metadata` row names its own file as its snapshot id, so the incremental file's row moves
/// into the classic copy and the copy is vacuumed again.  After that, identical content means
/// identical bytes.
#[cfg(feature = "__test-double-snapshots")]
fn align_classic(incremental_path: &str, classic_path: &str) {
    let classic =
        rusqlite::Connection::open(classic_path).expect("the classic twin opens read-write");
    let incremental = rusqlite::Connection::open_with_flags(
        incremental_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("the incremental snapshot opens read-only");
    let bytes: Vec<u8> = incremental
        .query_row("SELECT data FROM _metadata WHERE key = 'meta'", (), |r| {
            r.get(0)
        })
        .expect("the incremental snapshot carries its boundary row");
    classic
        .execute("DELETE FROM _metadata", ())
        .expect("the classic twin's metadata table clears");
    classic
        .execute(
            "INSERT INTO _metadata (key, data) VALUES ('meta', $1)",
            rusqlite::params![bytes],
        )
        .expect("the incremental boundary row moves into the classic twin");
    drop(incremental);
    classic
        .execute("VACUUM main", ())
        .expect("the classic twin vacuums after the metadata swap");
    drop(classic);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incremental_snapshots_rebuild_in_place_stay_consistent() {
    let port = 36181;
    let dir = fresh("in_place");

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

    // The FK-violating batch never made it onto the log: the client probes a batch before it
    // proposes it, the probe rejects it, and nothing of it - not even its first statement -
    // reaches the leader.  What the log holds is exactly the successful statements.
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
    // rebuild that same file in place.
    let name = single_snapshot(&dir).await;
    let (rows, sum) = {
        let (rows, sum, _) = snapshot_state(&dir, &name);
        (rows, sum)
    };
    assert!(
        rows > 0,
        "the seeded snapshot holds the writes at its boundary"
    );
    assert!(sum > 0);

    // Watch the chain rebuild while the log keeps flowing: every boundary climb is one
    // completed rebuild.  The writer stays fully responsive throughout - the inserts below land
    // while the chain rebuilds.
    let mut last_boundary = snapshot_state(&dir, &name).2;
    let mut rebuilds = 0usize;
    let mut settle = std::time::Instant::now();
    let watch = std::time::Instant::now();
    while settle.elapsed() < Duration::from_secs(3) {
        let name = single_snapshot(&dir).await;
        let (_, _, boundary) = snapshot_state(&dir, &name);
        if boundary > last_boundary {
            rebuilds += 1;
            last_boundary = boundary;
            settle = std::time::Instant::now();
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
    assert!(
        rebuilds >= 3,
        "the chain must rebuild repeatedly while writes flow, saw {rebuilds} boundary climbs"
    );

    // Drive the chain to full coverage: a snapshot boundary is capped by the committed position
    // at trigger time, and a trigger re-arms only after a full threshold of fresh entries, so
    // continued writes are what pull the chain along - exactly what a busy node does naturally.
    let start = std::time::Instant::now();
    let (rows, _) = loop {
        let name = single_snapshot(&dir).await;
        assert_eq!(
            name,
            single_snapshot(&dir).await,
            "an incremental rebuild must grow the existing file, not publish a new one"
        );
        let state = snapshot_state(&dir, &name);
        if state.0 == written {
            break (state.0, state.1);
        }
        assert!(
            state.0 < written,
            "a snapshot never leads the live database: {} > {written}",
            state.0
        );
        assert!(
            start.elapsed() < DRIVE_TIMEOUT,
            "the driven rebuild chain never covered every row: {} of {written}",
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
    };

    // Prefix equality: everything the snapshot holds is exactly the live database's content up
    // to its boundary.  At driven parity the tables must agree in count and content for every
    // entry kind: rows, the migration tables, and the statement log.
    let mut row = client
        .query_raw_one("SELECT count(*) AS c FROM rows", Vec::new())
        .await
        .unwrap();
    let live_rows: i64 = row.get("c");
    assert_eq!(
        live_rows, written,
        "the driven chain ends with full coverage"
    );

    let name = single_snapshot(&dir).await;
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
    let (_, snap_sum, _) = snapshot_state(&dir, &name);
    assert_eq!(
        live_prefix_rows, rows,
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

    // The double-snapshots proof: the builder published a classic `VACUUM INTO` snapshot of
    // this same boundary as `{name}-classic`, next to the file the incremental chain rebuilt.
    // Same boundary, same tables, same rows, same bytes.
    #[cfg(feature = "__test-double-snapshots")]
    {
        let name = single_snapshot(&dir).await;
        let twin_path = format!("{CHAIN_DIR}/{name}");
        let classic_path = format!("{CHAIN_DIR}/{name}-classic");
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
        let classic_meta = decode_meta(&classic_meta);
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

        align_classic(&twin_path, &classic_path);
        assert_eq!(
            content_hash(&classic_path),
            content_hash(&twin_path),
            "the classic VACUUM INTO twin and the incrementally rebuilt snapshot must be \
            content-identical"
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
