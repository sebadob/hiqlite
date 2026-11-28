use crate::{Cache, TEST_DATA_DIR, log};
use hiqlite::tls::ServerTlsConfig;
use hiqlite::{Client, Error, Node, NodeConfig, NodeMarker, NodeMarkers, start_node_with_cache};
use std::time::Duration;
use tokio::{fs, task, time};

pub const SECRET_API: &str = "qweqweqweqweqweqwe";
pub const SECRET_METRICS: &str = "metricsmetricsmetrics";

/// Which side of a (re)started cluster runs TLS. It is passed explicitly at every cluster start so
/// a single test run can rotate through all plain/TLS combinations across the restarts in main.rs.
#[derive(Clone, Copy)]
pub struct TlsCombo {
    pub api: bool,
    pub raft: bool,
}

fn tls_side(enabled: bool) -> Option<ServerTlsConfig> {
    if enabled {
        Some(ServerTlsConfig::TlsAutoCertificates)
    } else {
        None
    }
}

pub async fn start_test_cluster(combo: TlsCombo) -> Result<(Client, Client, Client), Error> {
    let handle_client_1 = task::spawn(start_node_with_cache::<Cache>(build_config(1, combo).await));
    let handle_client_2 = task::spawn(start_node_with_cache::<Cache>(build_config(2, combo).await));
    let handle_client_3 = task::spawn(start_node_with_cache::<Cache>(build_config(3, combo).await));

    let client_1 = handle_client_1.await??;
    let client_2 = handle_client_2.await??;
    let client_3 = handle_client_3.await??;

    Ok((client_1, client_2, client_3))
}

/// The node line markers of a test cluster's node list, keyed by node id.
pub fn markers(markers: &[(u64, NodeMarker)]) -> NodeMarkers {
    markers.iter().copied().collect()
}

pub fn nodes() -> Vec<Node> {
    vec![
        Node {
            id: 1,
            addr_raft: "127.0.0.1:32001".to_string(),
            addr_api: "127.0.0.1:31001".to_string(),
        },
        Node {
            id: 2,
            addr_raft: "127.0.0.1:32002".to_string(),
            addr_api: "127.0.0.1:31002".to_string(),
        },
        Node {
            id: 3,
            addr_raft: "127.0.0.1:32003".to_string(),
            addr_api: "127.0.0.1:31003".to_string(),
        },
    ]
}

pub async fn build_config(node_id: u64, combo: TlsCombo) -> NodeConfig {
    build_config_with_nodes(node_id, nodes(), TEST_DATA_DIR, combo).await
}

// `BackupConfig` is not re-exported by the crate, so an integration test cannot name the type
// for `default_trait_access`.
#[allow(clippy::default_trait_access)]
pub async fn build_config_with_nodes(
    node_id: u64,
    nodes: Vec<Node>,
    data_dir_base: &str,
    combo: TlsCombo,
) -> NodeConfig {
    let dir_1 = format!("{data_dir_base}/node_1");
    let dir_2 = format!("{data_dir_base}/node_2");
    let dir_3 = format!("{data_dir_base}/node_3");

    fs::create_dir_all(&dir_1).await.unwrap();
    fs::create_dir_all(&dir_2).await.unwrap();
    fs::create_dir_all(&dir_3).await.unwrap();

    let data_dir = match node_id {
        1 => dir_1.clone().into(),
        2 => dir_2.clone().into(),
        3 => dir_3.clone().into(),
        _ => unreachable!(),
    };

    let mut config = NodeConfig::from_toml("../hiqlite.toml", None, None, None)
        .await
        .unwrap();

    config.node_id = node_id;
    config.nodes = nodes;
    config.data_dir = data_dir;
    config.log_statements = true;
    // very tiny WAL to make sure log roll-overs will happen during tests
    config.wal_size = 8 * 1024;
    config.raft_config = NodeConfig::default_raft_config(1000);

    // which side runs TLS is chosen by the caller via the passed combo so a plain/TLS combination
    // can be exercised per cluster start without touching the node wiring
    config.tls_raft = tls_side(combo.raft);
    config.tls_api = tls_side(combo.api);

    config.secret_raft = "asdasdasdasdasdasd".to_string();
    config.secret_api = SECRET_API.to_string();
    config.secret_metrics = Some(SECRET_METRICS.to_string());

    config.backup_config = Default::default();
    // A prefix of our own, so the tests prove that backups are named by the config, and that the
    // cleanup jobs only ever touch files with exactly this prefix.
    config.backup_file_prefix = "test_bkp".into();
    config.cache_storage_disk = false;

    config
}

pub async fn wait_for_healthy_cluster(
    client_1: &Client,
    client_2: &Client,
    client_3: &Client,
) -> Result<(), Error> {
    for i in 1..=3 {
        loop {
            time::sleep(Duration::from_secs(1)).await;

            let client = match i {
                1 => client_1,
                2 => client_2,
                3 => client_3,
                _ => unreachable!(),
            };

            let healthy_db = client.is_healthy_db().await;
            let healthy_cache = client.is_healthy_cache().await;

            if healthy_db.is_ok() && healthy_cache.is_ok() {
                log(format!("Node {i} is healthy"));
                break;
            }
            log(format!("Waiting for Node {i} to become healthy"));
        }
    }

    let metrics = client_1.metrics_db().await?;
    assert!(metrics.running_state.is_ok());
    let node_count = metrics.membership_config.membership().nodes().count();
    assert_eq!(node_count, 3);

    let metrics = client_1.metrics_cache().await?;
    assert!(metrics.running_state.is_ok());
    let node_count = metrics.membership_config.membership().nodes().count();
    assert_eq!(node_count, 3);

    Ok(())
}
