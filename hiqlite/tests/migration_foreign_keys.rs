#![cfg(all(feature = "sqlite", feature = "macros", feature = "auto-heal"))]

use hiqlite::{AppliedMigration, Client, Error, Node, NodeConfig};
use std::time::{Duration, Instant};
use tokio::time::sleep;

const PORT_1: u16 = 36501;
const PORT_2: u16 = 36503;
const DATA_DIR: &str = "../target/test_data/migration_foreign_keys";

#[derive(rust_embed::Embed)]
#[folder = "tests/migrations_foreign_keys"]
struct Migrations;

fn node(id: u64, port_api: u16) -> Node {
    Node {
        id,
        addr_raft: format!("127.0.0.1:{}", port_api + 1),
        addr_api: format!("127.0.0.1:{port_api}"),
    }
}

fn nodes() -> Vec<Node> {
    vec![node(1, PORT_1), node(2, PORT_2)]
}

fn config(node_id: u64, dir: &str) -> NodeConfig {
    let config = NodeConfig {
        node_id,
        nodes: nodes(),
        data_dir: dir.to_string().into(),
        secret_raft: "SuperSecureSecret1337".to_string(),
        secret_api: "SuperSecureSecret1337".to_string(),
        read_pool_size: 2,
        raft_config: NodeConfig::default_raft_config(1000),
        ..Default::default()
    };
    #[cfg(any(feature = "s3", feature = "dashboard"))]
    let config = {
        let mut config = config;
        config.enc_keys.enc_key_active = "k1".into();
        config.enc_keys.enc_keys = vec![("k1".into(), vec![7u8; 32])];
        config
    };
    config
}

async fn start_cluster() -> Result<(Client, Client), Error> {
    let (client_1, client_2) = tokio::join!(
        hiqlite::start_node(config(1, &format!("{DATA_DIR}/node_1"))),
        hiqlite::start_node(config(2, &format!("{DATA_DIR}/node_2")))
    );
    Ok((client_1?, client_2?))
}

async fn assert_migration(client: &Client) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match client
            .query_raw_one("SELECT value FROM fk_parent WHERE id = 1", Vec::new())
            .await
        {
            Ok(mut row) => {
                assert_eq!(row.get::<String>("value"), "kept");
                break;
            }
            Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(50)).await,
            Err(err) => return Err(err),
        }
    }

    let mut row = client
        .query_raw_one("SELECT parent_id FROM fk_child WHERE id = 10", Vec::new())
        .await?;
    assert_eq!(row.get::<i64>("parent_id"), 1);

    let migrations: Vec<AppliedMigration> = client
        .query_map("SELECT * FROM _migrations ORDER BY id ASC", Vec::new())
        .await?;
    assert_eq!(migrations.len(), 1);
    assert_eq!(migrations[0].name, "rebuild_fk");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn marked_migration_cluster_and_startup_replay() -> Result<(), Error> {
    let _ = std::fs::remove_dir_all(DATA_DIR);
    std::fs::create_dir_all(DATA_DIR).unwrap();

    let (client_1, client_2) = start_cluster().await?;
    client_1
        .wait_for_cluster_sync_timeout(Duration::from_secs(60))
        .await?;
    client_2
        .wait_for_cluster_sync_timeout(Duration::from_secs(60))
        .await?;

    client_1.migrate::<Migrations>().await?;
    assert_migration(&client_1).await?;
    assert_migration(&client_2).await?;

    let res = client_1
        .execute(
            "INSERT INTO fk_child (id, parent_id) VALUES (11, 999)",
            Vec::new(),
        )
        .await;
    assert!(
        res.is_err(),
        "foreign keys must be back on after the migration"
    );

    client_1.shutdown().await?;
    client_2.shutdown().await?;
    drop(client_1);
    drop(client_2);

    // Simulate a killed node whose database must be rebuilt from its own committed log.
    std::fs::write(format!("{DATA_DIR}/node_2/state_machine/lock"), b"").unwrap();
    let (client_1, client_2) = start_cluster().await?;
    client_1
        .wait_for_cluster_sync_timeout(Duration::from_secs(60))
        .await?;
    client_2
        .wait_for_cluster_sync_timeout(Duration::from_secs(60))
        .await?;
    assert_migration(&client_1).await?;
    assert_migration(&client_2).await?;

    client_1.shutdown().await?;
    client_2.shutdown().await?;
    Ok(())
}
