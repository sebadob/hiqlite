use crate::self_heal::test_self_healing;
use futures_util::future::join_all;
use hiqlite::Error;
use hiqlite::macros::CacheVariants;
use std::fmt::{Debug, Display};
use std::time::Duration;
use std::{env, fs, process};
use tokio::time;
use tracing::info;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

mod backup;
mod backup_restore;
mod batch;
mod cache;
mod check;
mod dlock;
mod election_disable;
mod execute_query;
mod idle_heartbeats;
mod learner_only;
mod listen_notify;
mod master_slave_switch;
mod migration;
mod query_stream;
mod remote_only;
mod self_heal;
mod start;
mod transaction;
mod type_conversions;

pub const TEST_DATA_DIR: &str = "tests/data_test";

#[derive(Debug, CacheVariants)]
enum Cache {
    One,
    Two,
    Three,
}

#[tokio::test(flavor = "multi_thread")]
// #[tokio::test(start_paused = true)]
async fn test_cluster() {
    // let console_layer = console_subscriber::spawn();

    set_panic_hook();

    // always start clean
    unsafe { env::remove_var("HQL_BACKUP_RESTORE") };
    let _ = fs::remove_dir_all(TEST_DATA_DIR);

    dotenvy::from_filename("../config").ok();

    let tracing_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_thread_ids(true)
        .with_level(true)
        .with_filter(
            EnvFilter::builder()
                .with_default_directive("info".parse().unwrap())
                .from_env_lossy(),
        );

    tracing_subscriber::registry()
        // .with(console_layer)
        .with(tracing_layer)
        .init();

    match exec_tests().await {
        Ok(()) => {
            log("All tests successful");
            // TODO sometimes the test gets stuck here
            process::exit(0);
        }
        Err(err) => {
            panic!("\n!!!\n{err}\n!!!\n");
        }
    }
}

async fn exec_tests() -> Result<(), Error> {
    log("Starting cluster");
    // A distinct plain/TLS combination is passed at every restart below, so a single run rotates
    // through all of them. This first start runs both sides over TLS.
    let combo = start::TlsCombo {
        api: true,
        raft: true,
    };
    let (client_1, client_2, client_3) = start::start_test_cluster(combo).await?;
    log("Cluster has been started");

    start::wait_for_healthy_cluster(&client_1, &client_2, &client_3).await?;
    log("Cluster is healthy");

    log("Starting the idle phase test");
    idle_heartbeats::test_idle_cluster_keeps_its_state([&client_1, &client_2, &client_3]).await?;
    log("Idle phase test finished");

    debug(&client_1.metrics_db().await?);
    debug(&client_1.metrics_cache().await?);

    log("Starting migration tests");
    migration::test_migrations(&client_1, &client_2, &client_3).await?;
    log("Migration tests finished");

    log("Starting data insertion and query tests");
    execute_query::test_execute_query(&client_1, &client_2, &client_3).await?;
    log("Basic query tests finished");

    log("Starting query stream tests");
    query_stream::test_query_streams(&client_1).await?;
    log("Query stream tests finished");

    log("Starting Transaction tests");
    transaction::test_transactions(&client_1, &client_2, &client_3).await?;
    log("Transaction tests finished");

    log("Starting batch tests");
    batch::test_batch(&client_1, &client_2, &client_3).await?;
    log("Batch tests finished");

    log("Starting SQL type conversion tests");
    type_conversions::test_type_conversions(&client_1).await?;
    log("SQL type conversion tests finished");

    log("Test cache operations");
    cache::test_cache(&client_1, &client_2, &client_3).await?;
    log("Cache operations finished");

    log("Test listen / notify");
    listen_notify::test_listen_notify(&client_1, &client_2, &client_3).await?;
    log("listen / notify finished");

    log("Test distributed locks");
    dlock::test_dlock(&client_1, &client_2, &client_3).await?;
    log("Distributed locks tests finished");

    log("Test remote-only client");
    remote_only::test_remote_only_client(combo.api).await?;
    log("Remote-only client tests finished");

    log("Test shutdown and restart");
    for result in join_all([
        client_1.shutdown(),
        client_2.shutdown(),
        client_3.shutdown(),
    ])
    .await
    {
        result?;
    }
    log("Clients shutdown complete");

    // logs sync task runs every 200ms -> needs to catch the closed channel
    time::sleep(Duration::from_millis(250)).await;

    // Restart with only the API side over TLS.
    let (client_1, client_2, client_3) = start::start_test_cluster(start::TlsCombo {
        api: true,
        raft: false,
    })
    .await?;
    log("Cluster has been restarted");

    start::wait_for_healthy_cluster(&client_1, &client_2, &client_3).await?;
    log("Cluster is healthy again");

    cache::insert_test_value_cache(&client_1).await?;

    log("Make sure all data is ok");
    check::is_client_db_healthy(&client_1, Some(1)).await?;
    check::is_client_db_healthy(&client_2, Some(1)).await?;
    check::is_client_db_healthy(&client_3, Some(1)).await?;
    log("All client DB's are healthy after restart");

    log("Starting backup tests");
    backup::test_backup(&client_1, combo.api).await?;
    log("Backup tests finished");

    // BEGIN: test S3 backup restore
    log("Change current database as preparation for backup restore tests");
    backup::test_backup_restore_prerequisites(&client_1).await?;
    log("Current database has been changed");

    log("Shutting down nodes");
    for result in join_all([
        client_1.shutdown(),
        client_2.shutdown(),
        client_3.shutdown(),
    ])
    .await
    {
        result?;
    }

    // just give the s3 upload task in the background some time to finish
    time::sleep(Duration::from_millis(1000)).await;

    let restore_from = if env::var("TEST_SKIP_S3_RESTORE").as_deref() == Ok("true") {
        "file"
    } else {
        "S3"
    };
    log(format!(
        "Trying to start the cluster again after shutdown with restore from {restore_from} backup"
    ));
    // Restore with only the Raft side over TLS.
    let (client_1, client_2, client_3) = backup_restore::start_test_cluster_with_backup(
        backup_restore::Restore::EnvVar,
        restore_from == "file",
        start::TlsCombo {
            api: false,
            raft: true,
        },
    )
    .await?;

    log("Cluster has been started again");

    start::wait_for_healthy_cluster(&client_1, &client_2, &client_3).await?;
    log("Cluster is healthy again");
    backup_restore::test_pre_restore_state_discarded().await;
    // END: test S3 backup restore

    // BEGIN: test local file backup restore
    log("Change current database as preparation for backup restore tests");
    backup::test_backup_restore_prerequisites(&client_1).await?;
    log("Current database has been changed");

    log("Shutting down nodes");
    for result in join_all([
        client_1.shutdown(),
        client_2.shutdown(),
        client_3.shutdown(),
    ])
    .await
    {
        result?;
    }

    time::sleep(Duration::from_millis(1000)).await;

    log("Trying to start the cluster again after shutdown with restore from local file backup");
    log("This start uses the explicit backup source of `start_node_with_cache_from_backup`");
    // Restore with both sides plain.
    let (client_1, client_2, client_3) = backup_restore::start_test_cluster_with_backup(
        backup_restore::Restore::Explicit,
        true,
        start::TlsCombo {
            api: false,
            raft: false,
        },
    )
    .await?;
    log("Cluster has been started again");

    start::wait_for_healthy_cluster(&client_1, &client_2, &client_3).await?;
    log("Cluster is healthy again");
    backup_restore::test_pre_restore_state_discarded().await;
    // ENV: test local file backup restore

    cache::insert_test_value_cache(&client_1).await?;

    time::sleep(Duration::from_millis(1000)).await;

    log("Make sure databases are correctly restored");
    backup_restore::test_db_is_healthy_after_restore(&client_1).await?;
    backup_restore::test_db_is_healthy_after_restore(&client_2).await?;
    backup_restore::test_db_is_healthy_after_restore(&client_3).await?;

    // we need to wait a bit until all backup nodes have created a new snapshot
    time::sleep(Duration::from_millis(1000)).await;

    log("Start self-healing capabilities tests");
    // The cluster is still on the plain/plain combo from the local-file restore above, so every
    // node restarted inside the self-heal section must match it.
    test_self_healing(
        client_1,
        client_2,
        client_3,
        start::TlsCombo {
            api: false,
            raft: false,
        },
    )
    .await?;
    log("Self-healing capabilities tests finished");

    Ok(())
}

fn set_panic_hook() {
    std::panic::set_hook(Box::new(|panic| {
        eprintln!("{panic}\n");

        if let Some(location) = panic.location() {
            tracing::error!(
                message = %panic,
                panic.file = location.file(),
                panic.line = location.line(),
                panic.column = location.column(),
            );
            eprintln!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            );
        } else {
            tracing::error!(message = %panic);
        }

        process::exit(1);
    }));
}

pub fn log<S: Display>(s: S) {
    info!("\n\n>>> {}\n", s);
}

#[allow(unused)]
pub fn debug<S: Debug>(s: &S) {
    info!("\n\n>>> {:?}\n", s);
}
