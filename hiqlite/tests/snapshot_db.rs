//! `Client::snapshot_db()` builds a snapshot and purges the logs it covers, so that the log does
//! not start at ID 1 anymore.

#![cfg(feature = "sqlite")]

use hiqlite::{Node, NodeConfig, Param};
use std::time::Duration;

const PORT: u16 = 36311;
const PORT_QUORUM_1: u16 = 36321;
const PORT_QUORUM_2: u16 = 36323;

fn node(id: u64, port_api: u16) -> Node {
    Node {
        id,
        addr_raft: format!("127.0.0.1:{}", port_api + 1),
        addr_api: format!("127.0.0.1:{port_api}"),
    }
}

fn config(node_id: u64, nodes: Vec<Node>, dir: &str) -> NodeConfig {
    let c = NodeConfig {
        node_id,
        nodes,
        data_dir: dir.to_string().into(),
        secret_raft: "SuperSecureSecret1337".to_string(),
        secret_api: "SuperSecureSecret1337".to_string(),
        ..Default::default()
    };
    #[cfg(any(feature = "s3", feature = "dashboard"))]
    let c = {
        let mut c = c;
        c.enc_keys.enc_key_active = "k1".into();
        c.enc_keys.enc_keys = vec![("k1".into(), vec![7u8; 32])];
        c
    };
    c
}

fn fresh(case: &str) -> String {
    let dir = format!("../target/test_data/snapshot_db/{case}");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The first log ID that is still in the log, which is 1 as long as nothing was purged.
async fn first_log(client: &hiqlite::Client) -> u64 {
    client
        .metrics_db()
        .await
        .unwrap()
        .purged
        .map_or(1, |id| id.index + 1)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_db_purges_the_first_log_id() {
    let dir = fresh("single");
    let client = hiqlite::start_node(config(1, vec![node(1, PORT)], &dir))
        .await
        .unwrap();
    client.wait_until_healthy_db().await;
    client
        .execute("CREATE TABLE rows (id INTEGER PRIMARY KEY)", Vec::new())
        .await
        .unwrap();
    client
        .execute("INSERT INTO rows (id) VALUES ($1)", vec![Param::from(1)])
        .await
        .unwrap();
    assert_eq!(first_log(&client).await, 1);

    tokio::time::timeout(Duration::from_secs(60), client.snapshot_db())
        .await
        .expect("snapshot_db finishes")
        .unwrap();
    // the purge is done once `snapshot_db()` returns
    let first = first_log(&client).await;
    assert!(first > 1, "the log still starts at ID 1");
    let metrics = client.metrics_db().await.unwrap();
    assert!(
        metrics.snapshot.is_some_and(|id| id.index + 1 >= first),
        "the snapshot does not cover the purged logs: {:?}, first log {first}",
        metrics.snapshot
    );

    // a second call on a node that already has a snapshot moves the first log ID forward again
    tokio::time::timeout(Duration::from_secs(60), client.snapshot_db())
        .await
        .expect("snapshot_db finishes")
        .unwrap();
    assert!(first_log(&client).await > first);

    client.shutdown().await.unwrap();
}

/// A leader that has lost its quorum cannot write the logs, so `snapshot_db()` must give up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_db_gives_up_without_quorum() {
    let nodes = || vec![node(1, PORT_QUORUM_1), node(2, PORT_QUORUM_2)];
    let client_1 = hiqlite::start_node(config(1, nodes(), &fresh("quorum_1")))
        .await
        .unwrap();
    let client_2 = hiqlite::start_node(config(2, nodes(), &fresh("quorum_2")))
        .await
        .unwrap();
    client_2
        .wait_for_cluster_sync_timeout(Duration::from_secs(60))
        .await
        .unwrap();
    for _ in 0..100 {
        let metrics = client_1.metrics_db().await.unwrap();
        if metrics.membership_config.membership().voter_ids().count() == 2
            && metrics.current_leader == Some(1)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    client_2.shutdown().await.unwrap();
    drop(client_2);

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        client_1.snapshot_db_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("snapshot_db_timeout() does not return without a quorum");
    assert!(
        matches!(
            res,
            Err(hiqlite::Error::Timeout(_) | hiqlite::Error::LeaderChange(_))
        ),
        "{res:?}"
    );

    client_1.shutdown().await.unwrap();
}
