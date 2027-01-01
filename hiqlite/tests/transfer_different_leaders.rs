//! The sqlite and the cache group elect their leaders independently, so `transfer_leader` must work
//! while they have different ones.
#![cfg(all(feature = "sqlite", feature = "cache", feature = "macros"))]

use hiqlite::{Client, Node, NodeConfig, start_node_with_cache};
use std::borrow::Cow;
use std::time::Duration;
use tokio::{fs, task, time};

const SECRET: &str = "SuperSecureSecret1337";
const DATA_DIR: &str = "tests/data_test_transfer_different_leaders";

#[derive(Debug, hiqlite::macros::CacheVariants)]
#[allow(dead_code)]
enum Cache {
    One,
}

fn nodes() -> Vec<Node> {
    (1..=3)
        .map(|id| Node {
            id,
            addr_raft: format!("127.0.0.1:{}", 37570 + id),
            addr_api: format!("127.0.0.1:{}", 37560 + id),
        })
        .collect()
}

fn config(node_id: u64) -> NodeConfig {
    let mut config = NodeConfig {
        node_id,
        nodes: nodes(),
        data_dir: Cow::from(format!("{DATA_DIR}/node_{node_id}")),
        secret_raft: SECRET.to_string(),
        secret_api: SECRET.to_string(),
        shutdown_delay: Duration::from_secs(3),
        ..Default::default()
    };
    // no election of its own may move a leader on a busy machine
    config.raft_config.election_timeout_min = 1_000;
    config.raft_config.election_timeout_max = 2_000;
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn transfer_leader_works_while_the_groups_have_different_leaders() {
    let _ = fs::remove_dir_all(DATA_DIR).await;

    let handles = (1..=3)
        .map(|id| task::spawn(start_node_with_cache::<Cache>(config(id))))
        .collect::<Vec<_>>();
    let mut clients = Vec::new();
    for handle in handles {
        clients.push(handle.await.unwrap().unwrap());
    }
    let client = |id: u64| &clients[id as usize - 1];
    wait_for_leaders(&clients, |sqlite, cache| sqlite == 1 && cache == 1).await;

    let sqlite = move_sqlite_away_from(&clients, 1).await;
    let other = 5 - sqlite;

    // a node that leads no group cannot hand over anything
    let err = client(other).transfer_leadership(1).await.unwrap_err();
    assert!(err.is_forward_to_leader().is_some(), "{err:?}");

    // the target leads the only group of the node already, so nothing is left to do
    client(sqlite).transfer_leadership(sqlite).await.unwrap();
    wait_for_leaders(&clients, |s, c| s == sqlite && c == 1).await;

    // node 1 hands over the cache group, and the sqlite group of the other leader stays there
    let members = client(1).transfer_leadership(other).await.unwrap();
    assert_eq!(members.cache.leader, Some(other), "{members:?}");
    assert_eq!(members.sqlite.leader, Some(sqlite), "{members:?}");
    wait_for_leaders(&clients, |s, c| s == sqlite && c == other).await;

    // the sqlite leader brings both groups together again
    client(sqlite).transfer_leadership(other).await.unwrap();
    wait_for_leaders(&clients, |s, c| s == other && c == other).await;

    // One call of a remote client is enough to bring both groups to the target. This one still
    // takes `other` for the sqlite leader, while that node only leads the cache group by now.
    let remote = Client::remote(
        nodes().into_iter().map(|node| node.addr_api).collect(),
        false,
        false,
        SECRET.to_string(),
        false,
        None,
        None,
    )
    .await
    .unwrap();
    let sqlite = move_sqlite_away_from(&clients, other).await;
    let target = 6 - other - sqlite;
    let members = remote.transfer_leadership(target).await.unwrap();
    assert_eq!(members.sqlite.leader, Some(target), "{members:?}");
    assert_eq!(members.cache.leader, Some(target), "{members:?}");
    wait_for_leaders(&clients, |s, c| s == target && c == target).await;

    for client in clients {
        let _ = time::timeout(Duration::from_secs(30), client.shutdown()).await;
    }
    let _ = fs::remove_dir_all(DATA_DIR).await;
}

/// Make another node the leader of the sqlite group only, and return its id.
///
/// The leader leaves the group, which hands the leadership over, and then joins it again.
async fn move_sqlite_away_from(clients: &[Client], leader: u64) -> u64 {
    let http = reqwest::Client::new();
    let send = async |method: reqwest::Method, node_id: u64, path: &str, body: String| {
        let addr = &nodes()[node_id as usize - 1].addr_api;
        let res = http
            .request(method, format!("http://{addr}/cluster/{path}/sqlite"))
            .bearer_auth(SECRET)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = res.status();
        assert!(
            status.is_success(),
            "{path}: {status} {:?}",
            res.text().await
        );
    };

    let body = format!(r#"{{"node_id":{leader},"stay_as_learner":false}}"#);
    send(reqwest::Method::DELETE, leader, "membership", body).await;

    let remaining = clients
        .iter()
        .enumerate()
        .filter(|(i, _)| *i as u64 + 1 != leader)
        .map(|(_, client)| client.clone())
        .collect::<Vec<_>>();
    let (sqlite, _) = wait_for_leaders(&remaining, |s, c| s != leader && c == leader).await;

    let node = &nodes()[leader as usize - 1];
    let body = format!(
        r#"{{"node_id":{leader},"addr_api":"{}","addr_raft":"{}"}}"#,
        node.addr_api, node.addr_raft
    );
    send(reqwest::Method::POST, sqlite, "add_learner", body.clone()).await;
    send(reqwest::Method::POST, sqlite, "become_member", body).await;

    wait_for_leaders(clients, |s, c| s == sqlite && c == leader).await;
    sqlite
}

/// Wait until all given nodes agree on the leaders of both groups, `is_expected` accepts them, and
/// every group has all its voters again. Returns the sqlite and the cache leader.
async fn wait_for_leaders(
    clients: &[Client],
    is_expected: impl Fn(u64, u64) -> bool,
) -> (u64, u64) {
    let mut seen = Vec::new();
    for _ in 0..120 {
        seen.clear();
        for client in clients {
            let members = client.cluster_membership().await.unwrap();
            for state in members.into_values() {
                // without the node that just left the sqlite group, two voters are complete
                let complete =
                    state.sqlite.voters.len() >= clients.len() && state.cache.voters.len() == 3;
                seen.push((state.sqlite.leader, state.cache.leader, complete));
            }
        }
        if let (Some(sqlite), Some(cache), true) = seen[0]
            && seen.iter().all(|s| *s == seen[0])
            && is_expected(sqlite, cache)
        {
            return (sqlite, cache);
        }
        time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the groups did not get the expected leaders: {seen:?}");
}
