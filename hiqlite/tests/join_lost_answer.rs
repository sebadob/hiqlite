//! A joining node must become a voter even if it never sees the answer to its `add_learner`
//! request, while a node that was demoted on purpose must stay a learner over a restart.
#![cfg(feature = "sqlite")]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hiqlite::{Client, Node, NodeConfig, NodeMarker, start_node};
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::{fs, task, time};

const SECRET: &str = "SuperSecureSecret1337";
const JOIN_BUDGET: Duration = Duration::from_secs(45);

fn nodes(port: u16) -> Vec<Node> {
    (1..=3)
        .map(|id| Node {
            id,
            addr_raft: format!("127.0.0.1:{}", port + 10 + id as u16),
            addr_api: format!("127.0.0.1:{}", port + id as u16),
        })
        .collect()
}

fn config(node_id: u64, nodes: Vec<Node>, base: &str) -> NodeConfig {
    NodeConfig {
        node_id,
        nodes,
        data_dir: Cow::from(format!("{base}/node_{node_id}")),
        secret_raft: SECRET.to_string(),
        secret_api: SECRET.to_string(),
        shutdown_delay: Duration::from_secs(3),
        ..Default::default()
    }
}

/// Forwards everything to the API of `target`, but replaces every successful `add_learner` answer
/// with a gateway error. The leader has committed the learner by then, the joining node never
/// learns about it from the answer.
async fn proxy_losing_add_learner_answers(target: String, lost: Arc<AtomicUsize>) -> String {
    let client = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let router = Router::new().fallback(move |req: Request| {
        let (client, target, lost) = (client.clone(), target.clone(), lost.clone());
        async move { forward(&client, &target, &lost, req).await }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    task::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

async fn forward(
    client: &reqwest::Client,
    target: &str,
    lost: &AtomicUsize,
    req: Request,
) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    let res = client
        .request(parts.method, format!("http://{target}{path}"))
        .headers(parts.headers)
        .body(body)
        .send()
        .await;
    let Ok(res) = res else {
        return StatusCode::BAD_GATEWAY.into_response();
    };

    let status = res.status();
    if status.is_success() && path.starts_with("/cluster/add_learner/") {
        lost.fetch_add(1, Ordering::Relaxed);
        return StatusCode::BAD_GATEWAY.into_response();
    }
    (status, Body::from(res.bytes().await.unwrap())).into_response()
}

async fn is_voter(client: &Client, id: u64) -> bool {
    let metrics = client.metrics_db().await.unwrap();
    metrics.membership_config.voter_ids().any(|v| v == id)
}

async fn is_member(client: &Client, id: u64) -> bool {
    let metrics = client.metrics_db().await.unwrap();
    metrics.membership_config.nodes().any(|(v, _)| *v == id)
}

/// Starts a fresh cluster in which node 3 reaches the API of the others only through the lossy
/// proxies. All nodes start together, because node 1 does not initialize the cluster before the
/// others answer.
async fn join_with_lost_answers(port: u16, base: &str, marker: Option<NodeMarker>) -> [Client; 3] {
    let _ = fs::remove_dir_all(base).await;
    let _ = hiqlite::tls::default_crypto_provider().install_default();

    let lost = Arc::new(AtomicUsize::new(0));
    let mut nodes_proxied = nodes(port);
    for node in &mut nodes_proxied[..2] {
        node.addr_api = proxy_losing_add_learner_answers(node.addr_api.clone(), lost.clone()).await;
    }

    let start = |node_id: u64, nodes: Vec<Node>| {
        let mut config = config(node_id, nodes, base);
        config.markers = marker.iter().map(|marker| (3, *marker)).collect();
        task::spawn(time::timeout(JOIN_BUDGET, start_node(config)))
    };
    let handles = [
        start(1, nodes(port)),
        start(2, nodes(port)),
        start(3, nodes_proxied),
    ];
    let mut clients = Vec::with_capacity(3);
    for handle in handles {
        let client = handle
            .await
            .unwrap()
            .expect("a node never finished its start");
        clients.push(client.unwrap());
    }
    assert!(
        lost.load(Ordering::Relaxed) > 0,
        "the leader never answered an `add_learner` request of node 3, so nothing was tested"
    );

    clients.try_into().ok().unwrap()
}

async fn shutdown(clients: [Client; 3]) {
    for client in clients {
        let _ = time::timeout(Duration::from_secs(30), client.shutdown()).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_add_learner_answer_does_not_leave_the_node_a_learner() {
    let base = "../target/test_data/join_lost_answer/voter";
    let [client_1, client_2, client_3] = join_with_lost_answers(37500, base, None).await;

    assert!(is_voter(&client_1, 3).await, "node 3 is still a learner");
    assert!(is_voter(&client_3, 3).await, "node 3 is still a learner");

    // The way back: an operator demotes the node, and a restart must not promote it again.
    client_1.demote_node(3, true).await.unwrap();
    client_3.shutdown().await.unwrap();
    let client_3 = time::timeout(JOIN_BUDGET, start_node(config(3, nodes(37500), base)))
        .await
        .expect("node 3 never finished its restart")
        .unwrap();
    client_3.wait_until_healthy_db().await;
    for client in [&client_1, &client_3] {
        assert!(is_member(client, 3).await);
        assert!(!is_voter(client, 3).await, "the restart undid the demotion");
    }

    shutdown([client_1, client_2, client_3]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_add_learner_answer_does_not_promote_a_learner_only_node() {
    let base = "../target/test_data/join_lost_answer/learner_only";
    let clients = join_with_lost_answers(37530, base, Some(NodeMarker::LearnerOnly)).await;

    for client in [&clients[0], &clients[2]] {
        assert!(is_member(client, 3).await);
        assert!(!is_voter(client, 3).await, "a `learner_only` node votes");
    }

    shutdown(clients).await;
}
