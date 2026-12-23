use crate::app_state::AppState;
use crate::network::raft_server;
use crate::network::tcp_socket::{
    ConfiguredStreamAcceptor, configure_tcp_stream, create_listening_socket,
};
use crate::network::{api, management};
use crate::{CacheVariants, Client, Error, NodeConfig, init, store};
use axum::Router;
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use jiff::Timestamp;
use std::fmt::Debug;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::Mutex;
use tokio::task;
use tracing::{debug, error, info};

#[cfg(feature = "backup")]
use crate::backup;
#[cfg(feature = "dashboard")]
use crate::dashboard;

#[allow(clippy::extra_unused_type_parameters)]
pub async fn start_node_inner<C>(
    node_config: Box<NodeConfig>,
    #[cfg(feature = "backup")] backup_source: Option<crate::BackupSource>,
) -> Result<Client, Error>
where
    C: Debug + CacheVariants,
{
    node_config.is_valid()?;

    if crate::tls::default_crypto_provider()
        .install_default()
        .is_err()
    {
        debug!("Error installing default rustls crypto provider, may have been installed already");
    }

    let tls_api_client_config = node_config.tls_api.clone().map(|c| c.client_config());
    let tls_api = node_config.tls_api.is_some();
    let tls_raft = node_config.tls_raft.is_some();
    let tls_no_verify_api = node_config
        .tls_api
        .as_ref()
        .is_some_and(|c| c.danger_tls_no_verify());

    if let Err(err) = crate::v0_17_cold_restart_guard::check_cold_restart(&node_config).await {
        error!("Error during the v0.17 cold restart check for the cluster: {err:?}");
        return Err(err);
    }

    #[cfg(any(feature = "s3", feature = "dashboard"))]
    node_config.init_enc_keys();

    #[cfg(feature = "dashboard")]
    dashboard::init()?;

    #[cfg(all(feature = "backup", feature = "sqlite"))]
    let restore = backup::restore_backup_start(&node_config, backup_source).await?;

    let raft_config = Arc::new(
        node_config
            .raft_config
            .clone()
            .validate()
            .map_err(|err| Error::Config(format!("Invalid Raft config: {err}").into()))?,
    );

    let _do_reset_metadata =
        init::check_execute_reset(&node_config.data_dir, node_config.nodes.len()).await?;
    #[cfg(feature = "sqlite")]
    let raft_db =
        store::start_raft_db(&node_config, raft_config.clone(), _do_reset_metadata).await?;

    #[cfg(feature = "cache")]
    let raft_cache = store::start_raft_cache::<C>(&node_config, raft_config.clone()).await?;

    let (api_addr, rpc_addr) = {
        let node = node_config
            .nodes
            .iter()
            .find(|node| node.id == node_config.node_id)
            .cloned()
            .ok_or_else(|| {
                Error::Config(
                    format!(
                        "NodeConfig.node_id {} not found in NodeConfig.nodes",
                        node_config.node_id
                    )
                    .into(),
                )
            })?;

        let api_addr = build_listen_addr(
            &node_config.listen_addr_api,
            &node.addr_api,
            tls_api_client_config.is_some(),
        );
        let addr_raft = build_listen_addr(&node_config.listen_addr_raft, &node.addr_raft, tls_raft);

        (api_addr, addr_raft)
    };

    // Fail loudly if a listen address is not a valid `host:port` - e.g. because
    // `HQL_LISTEN_ADDR_API/RAFT` already contained a port, which would be appended twice here.
    let api_socket_addr = SocketAddr::from_str(&api_addr).map_err(|err| {
        Error::Config(format!("Invalid API listen address '{api_addr}': {err}").into())
    })?;
    let rpc_socket_addr = SocketAddr::from_str(&rpc_addr).map_err(|err| {
        Error::Config(format!("Invalid Raft listen address '{rpc_addr}': {err}").into())
    })?;

    #[cfg(feature = "sqlite")]
    let (tx_client_stream, rx_client_stream) = flume::bounded(1);

    let (api_server_alive, servers_closed) = flume::bounded(0);
    let raft_server_alive = api_server_alive.clone();

    // openraft calls `start` on a committed vote naming this node and `stop` when the leader id
    // moves away from it, which is exactly what `RaftMetrics::current_leader == Some(id)` reports,
    // because openraft names a leader only for a committed vote. The flags turn the client's
    // "am I the leader" check into an atomic load, and they are seeded from the metrics here
    // because the callbacks fire on changes only, never for the state a node starts in.
    #[cfg(feature = "sqlite")]
    let is_leader_db = AppState::leader_flag(&raft_db.raft, node_config.node_id).await;
    #[cfg(feature = "sqlite")]
    let leader_watch_db = AppState::watch_leader(&raft_db.raft, &is_leader_db);
    #[cfg(feature = "cache")]
    let is_leader_cache = AppState::leader_flag(&raft_cache.raft, node_config.node_id).await;
    #[cfg(feature = "cache")]
    let leader_watch_cache = AppState::watch_leader(&raft_cache.raft, &is_leader_cache);

    let state = Arc::new(AppState {
        app_start: Timestamp::now(),
        is_shutting_down: AtomicBool::new(false),
        servers_closed,
        #[cfg(feature = "backup")]
        backups_dir: format!("{}/state_machine/backups", node_config.data_dir),
        #[cfg(feature = "backup")]
        backup_file_prefix: node_config.backup_file_prefix.to_string(),
        id: node_config.node_id,
        #[cfg(feature = "cache")]
        nodes: node_config.nodes.clone(),
        addr_api: api_addr.clone(),
        #[cfg(feature = "sqlite")]
        raft_db,
        #[cfg(feature = "cache")]
        raft_cache,
        #[cfg(feature = "sqlite")]
        is_leader_db,
        #[cfg(feature = "cache")]
        is_leader_cache,
        #[cfg(feature = "sqlite")]
        leader_watch_db,
        #[cfg(feature = "cache")]
        leader_watch_cache,
        raft_lock: Arc::new(Mutex::new(())),
        secret_api: node_config.secret_api,
        secret_metrics: node_config.secret_metrics,
        secret_raft: node_config.secret_raft,
        #[cfg(feature = "dashboard")]
        dashboard: dashboard::DashboardState {
            password_dashboard: node_config.password_dashboard,
        },
        #[cfg(any(feature = "backup", feature = "dashboard"))]
        client_request_id: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(any(feature = "backup", feature = "dashboard"))]
        tx_client_stream: tx_client_stream.clone(),
        health_check_delay: node_config.health_check_delay,
        shutdown_delay: node_config.shutdown_delay,
        markers: node_config.markers.clone(),
        #[cfg(feature = "s3")]
        s3_config: node_config.s3_config.clone(),
    });

    // A Raft state reset starts a new log at ID 1 on top of the existing DB, exactly like a
    // backup restore. Without a snapshot and a purge of the first log ID, a node that joins later
    // would replay the log from ID 1 and never receive the existing data. A single node 1 is
    // always its own leader here, which `restore_backup_finish` needs.
    #[cfg(all(feature = "backup", feature = "sqlite"))]
    if let backup::RestoreStart::Applied(src) = &restore {
        backup::restore_backup_finish(&state, &node_config.data_dir, src.as_ref()).await;
    } else if _do_reset_metadata && node_config.node_id == 1 && node_config.nodes.len() == 1 {
        backup::restore_backup_finish(&state, &node_config.data_dir, None).await;
    }

    let (tx_shutdown, rx_shutdown) = tokio::sync::watch::channel(None);

    let router_internal = Router::new()
        // .route("/stream", get(raft_server_split::stream))
        .route("/stream/sqlite", get(raft_server::stream_sqlite))
        .route(
            "/stream/sqlite/heartbeat",
            get(raft_server::stream_sqlite_heartbeat),
        )
        .route("/stream/cache", get(raft_server::stream_cache))
        .route(
            "/stream/cache/heartbeat",
            get(raft_server::stream_cache_heartbeat),
        )
        .route("/health", get(api::health))
        .route("/ping", get(api::ping))
        .route("/version", get(api::get_version))
        // .layer(compression_middleware.clone().into_inner())
        .with_state(state.clone());

    info!("rpc internal listening on {}", &rpc_addr);

    let shutdown = shutdown_signal(rx_shutdown.clone());
    if let Some(config) = &node_config.tls_raft {
        let listener = create_listening_socket(rpc_socket_addr)
            .await
            .map_err(|err| {
                Error::Config(
                    format!("Cannot bind Raft listen address '{rpc_addr}': {err:?}").into(),
                )
            })?;
        let std_listener = listener
            .into_std()
            .expect("Converting a fresh, idle TCP listener to std should not fail");

        let config = config.server_config(&node_config.listen_addr_raft).await;
        let handle = axum_server::Handle::<std::net::SocketAddr>::new();
        let h_shutdown = handle.clone();
        task::spawn(Box::pin(async move {
            let _alive = raft_server_alive;
            let listener = std_listener;
            let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(config)
                .acceptor(ConfiguredStreamAcceptor);
            axum_server::from_tcp(listener)
                // errors when the socket is blocking
                .expect("properly configured TCP listener")
                .acceptor(acceptor)
                .handle(handle)
                .serve(router_internal.into_make_service())
                .await
                .map_err(|err| error!("Raft server stopped: {err}"))
        }));
        let rx = rx_shutdown.clone();
        task::spawn(async move {
            shutdown_signal(rx).await;
            h_shutdown.graceful_shutdown(Some(std::time::Duration::from_secs(10)));
        });
    } else {
        // Bind before spawning so that a bind failure fails startup loudly instead of
        // panicking inside the spawned task with a dropped JoinError.
        let listener = create_listening_socket(rpc_socket_addr)
            .await
            .map_err(|err| {
                Error::Config(
                    format!("Cannot bind Raft listen address '{rpc_addr}': {err:?}").into(),
                )
            })?;
        task::spawn(Box::pin(async move {
            let _alive = raft_server_alive;
            axum::serve(
                listener.tap_io(configure_tcp_stream),
                router_internal.into_make_service(),
            )
            .with_graceful_shutdown(shutdown)
            .await
            .map_err(|err| error!("Raft server stopped: {err}"))
        }));
    }

    let default_routes = Router::new()
        .nest(
            "/cluster",
            Router::new()
                .route("/add_learner/{raft_type}", post(management::add_learner))
                .route(
                    "/become_member/{raft_type}",
                    post(management::become_member),
                )
                .route(
                    "/membership/{raft_type}",
                    get(management::get_membership)
                        .post(management::post_membership)
                        .delete(management::leave_cluster),
                )
                .route(
                    "/membership",
                    get(management::get_members).delete(management::delete_members),
                )
                .route("/promote", post(management::post_promote))
                .route("/transfer_leader", post(management::post_transfer_leader))
                .route("/metrics/{raft_type}", get(management::metrics))
                .route(
                    "/election",
                    get(management::get_election)
                        .put(management::put_election)
                        .post(management::post_election),
                ),
        )
        .route("/listen", get(api::listen))
        .route("/stream/{raft_type}", get(api::stream))
        .route(
            "/backup",
            post(api::post_create_backup).get(api::get_backup_info),
        )
        .route("/metrics", get(api::get_metrics))
        .route("/health", get(api::health))
        .route("/ready", get(api::ready))
        .route("/ping", get(api::ping))
        .route("/version", get(api::get_version));

    #[cfg(not(feature = "dashboard"))]
    let router_api = default_routes.with_state(state.clone());
    #[cfg(feature = "dashboard")]
    let router_api = if state.dashboard.password_dashboard.is_some() {
        default_routes
            .route("/", get(dashboard::handlers::redirect_to_index))
            .nest(
                "/dashboard",
                Router::new()
                    .route("/", get(dashboard::handlers::redirect_to_index))
                    .nest(
                        "/api",
                        Router::new()
                            .route("/metrics", get(dashboard::handlers::get_metrics))
                            .route("/pow", get(dashboard::handlers::get_pow))
                            .route("/query", post(dashboard::handlers::post_query))
                            .route(
                                "/session",
                                get(dashboard::handlers::get_session)
                                    .post(dashboard::handlers::post_session),
                            )
                            .route("/tables", get(dashboard::handlers::get_tables))
                            .route(
                                "/tables/{filter}",
                                get(dashboard::handlers::get_tables_filtered),
                            ),
                    )
                    .layer(dashboard::middleware::middleware())
                    .fallback(dashboard::static_files::handler),
            )
            .with_state(state.clone())
    } else {
        default_routes.with_state(state.clone())
    };

    #[cfg(feature = "dashboard")]
    dashboard::set_api_tls(node_config.tls_api.is_some());

    info!("api external listening on {api_addr}");
    if let Some(config) = &node_config.tls_api {
        let listener = create_listening_socket(api_socket_addr)
            .await
            .map_err(|err| {
                Error::Config(
                    format!("Cannot bind API listen address '{api_addr}': {err:?}").into(),
                )
            })?;
        let std_listener = listener
            .into_std()
            .expect("Converting a fresh, idle TCP listener to std should not fail");

        let config = config.server_config(&node_config.listen_addr_api).await;
        let handle = axum_server::Handle::<std::net::SocketAddr>::new();
        let h_shutdown = handle.clone();
        task::spawn(Box::pin(async move {
            let _alive = api_server_alive;
            let listener = std_listener;
            let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(config)
                .acceptor(ConfiguredStreamAcceptor);
            axum_server::from_tcp(listener)
                // errors when the socket is blocking
                .expect("properly configured TCP listener")
                .acceptor(acceptor)
                .handle(handle)
                .serve(router_api.into_make_service())
                .await
                .map_err(|err| error!("API server stopped: {err}"))
        }));
        let rx = rx_shutdown.clone();
        task::spawn(async move {
            shutdown_signal(rx).await;
            h_shutdown.graceful_shutdown(Some(std::time::Duration::from_secs(10)));
        });
    } else {
        let listener = create_listening_socket(api_socket_addr)
            .await
            .map_err(|err| {
                Error::Config(
                    format!("Cannot bind API listen address '{api_addr}': {err:?}").into(),
                )
            })?;

        task::spawn(Box::pin(async move {
            let _alive = api_server_alive;
            axum::serve(
                listener.tap_io(configure_tcp_stream),
                router_api.into_make_service(),
            )
            .with_graceful_shutdown(shutdown_signal(rx_shutdown))
            .await
            .map_err(|err| error!("API server stopped: {err}"))
        }));
    }

    #[cfg(any(feature = "cache", feature = "sqlite"))]
    let root_ca_pem_api = node_config
        .tls_api
        .as_ref()
        .and_then(|c| c.root_ca_pem())
        .map(|p| p.to_vec());
    #[cfg(feature = "sqlite")]
    let member_db = {
        let st = state.clone();
        let nodes = node_config.nodes.clone();
        let node_id = node_config.node_id;
        let root_ca_pem = root_ca_pem_api.clone();

        task::spawn(Box::pin(async move {
            init::become_cluster_member(
                st,
                &crate::app_state::RaftType::Sqlite,
                node_id,
                &nodes,
                tls_api,
                tls_no_verify_api,
                root_ca_pem.as_deref(),
            )
            .await
        }))
    };

    #[cfg(feature = "cache")]
    let member_cache = {
        let st = state.clone();
        let nodes = node_config.nodes.clone();
        let node_id = node_config.node_id;
        let root_ca_pem = root_ca_pem_api.clone();

        task::spawn(Box::pin(async move {
            init::become_cluster_member(
                st,
                &crate::app_state::RaftType::Cache,
                node_id,
                &nodes,
                tls_api,
                tls_no_verify_api,
                root_ca_pem.as_deref(),
            )
            .await
        }))
    };

    #[cfg(feature = "sqlite")]
    member_db.await??;
    #[cfg(all(feature = "backup", feature = "sqlite"))]
    if let backup::RestoreStart::Rejoin(src) = restore {
        task::spawn(backup::discard_pre_restore_state(
            state.clone(),
            node_config.data_dir.to_string(),
            src,
        ));
    }
    #[cfg(feature = "cache")]
    member_cache.await??;

    let client = Client::new_local(
        state,
        tls_api_client_config,
        tls_no_verify_api,
        root_ca_pem_api.clone(),
        #[cfg(feature = "sqlite")]
        tx_client_stream,
        #[cfg(feature = "sqlite")]
        rx_client_stream,
        tx_shutdown,
        #[cfg(feature = "cache")]
        node_config.rate_limit_cache,
        #[cfg(feature = "sqlite")]
        node_config.rate_limit_db,
    )
    .await;

    #[cfg(feature = "backup")]
    backup::start_cron(
        client.clone(),
        node_config.backup_config,
        #[cfg(feature = "s3")]
        node_config.backup_file_prefix.to_string(),
        #[cfg(feature = "s3")]
        node_config.s3_config,
    );

    Ok(client)
}

/// The port will be split off from the `node_addr`
fn build_listen_addr(listen_addr: &str, node_addr: &str, tls: bool) -> String {
    let port = if let Some((_, port)) = node_addr.rsplit_once(':') {
        port
    } else if tls {
        "443"
    } else {
        "80"
    };
    format!("{listen_addr}:{port}")
}

async fn shutdown_signal(
    mut rx: tokio::sync::watch::Receiver<Option<crate::client::ShutdownResult>>,
) {
    let _ = rx.wait_for(Option::is_some).await;
}
