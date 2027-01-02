use crate::execute_query::TestData;
use crate::start::SECRET_API;
use crate::{Cache, check, log, start};
use hiqlite::macros::params;
use hiqlite::tls::RemoteClientTls;
use hiqlite::{Client, Error, Lock};
use jiff::Timestamp;
use std::time::Duration;
use tokio::{task, time};

pub async fn test_remote_only_client(tls_api: bool) -> Result<(), Error> {
    log("Make sure remote clients work fine with any member node, even if none leader");

    let nodes = start::nodes()
        .into_iter()
        .map(|n| n.addr_api)
        .collect::<Vec<_>>();

    let client_1 = Client::remote(
        nodes.clone(),
        if !tls_api {
            RemoteClientTls::Plaintext
        } else {
            RemoteClientTls::NoVerify
        },
        SECRET_API.to_string(),
        false,
        None,
        None,
    )
    .await?;
    check_client(&client_1, 1).await?;

    // only a node that runs its own Raft knows its startup replay progress
    assert!(client_1.is_startup_replay_done_db().is_err());
    assert!(client_1.is_startup_replay_done_cache().is_err());

    let client_2 = Client::remote(
        nodes,
        if !tls_api {
            RemoteClientTls::Plaintext
        } else {
            RemoteClientTls::NoVerify
        },
        SECRET_API.to_string(),
        false,
        None,
        None,
    )
    .await?;
    check_client(&client_2, 2).await?;

    log("Test Listen / Notify with remote clients");
    let msg = TestData {
        id: 12345,
        ts: Timestamp::now().as_second(),
        description: Some("Some Message".to_string()),
    };
    client_1.notify(&msg).await?;

    let res = client_1.listen::<TestData>().await?;
    assert_eq!(res, msg);
    let res = client_2.listen::<TestData>().await?;
    assert_eq!(res, msg);

    test_get_remove_atomicity(&client_1).await?;
    test_mixed_claim_atomicity(&client_1).await?;

    Ok(())
}

/// A non-atomic `get` + `delete` implementation would let two concurrent
/// `get_remove` calls both observe the value (the delete of the first lands
/// after the get of the second). On a remote client every step is a network
/// round trip, so the race window is wide and this probe fails reliably on
/// such an implementation.
async fn test_get_remove_atomicity(client: &Client) -> Result<(), Error> {
    log("Test get_remove atomicity from a remote client");
    let key = "atomic get_remove";
    for _ in 0..25 {
        client
            .put(Cache::One, key, &"atomic".to_string(), None)
            .await?;

        let (a, b) = tokio::join!(
            client.get_remove::<_, _, String>(Cache::One, key),
            client.get_remove::<_, _, String>(Cache::One, key),
        );

        let wins = [a?, b?].into_iter().flatten().count();
        assert_eq!(wins, 1, "exactly one concurrent get_remove must win");
    }

    Ok(())
}

/// A non-atomic implementation would let a `get_remove` and a `replace` both
/// observe the original value. The original value may be claimed at most once,
/// and it must never survive the round.
async fn test_mixed_claim_atomicity(client: &Client) -> Result<(), Error> {
    log("Test mixed get_remove / replace claims from a remote client");
    let key = "mixed claim";
    for _ in 0..25 {
        client
            .put(Cache::One, key, &"atomic".to_string(), None)
            .await?;

        let new_value = "replaced".to_string();
        let (a, b, r) = tokio::join!(
            client.get_remove::<_, _, String>(Cache::One, key),
            client.get_remove::<_, _, String>(Cache::One, key),
            client.replace::<_, _, String>(Cache::One, key, &new_value, None),
        );

        let claims = [a?, b?]
            .into_iter()
            .filter(|v| v.as_deref() == Some("atomic"))
            .count()
            + usize::from(r?.as_deref() == Some("atomic"));
        assert!(
            claims <= 1,
            "the original value must be claimed at most once"
        );

        let v: Option<String> = client.get(Cache::One, key).await?;
        assert!(
            v.as_deref() != Some("atomic"),
            "the original value must not survive any claim"
        );
    }

    client.delete(Cache::One, key).await?;

    Ok(())
}

async fn check_client(client: &Client, id: u64) -> Result<(), Error> {
    check::is_client_db_healthy(client, Some(id)).await?;

    log(format!("Test remote client {id} database"));

    // single execute / query
    let data = TestData {
        id: 1337,
        ts: Timestamp::now().as_second(),
        description: Some("My Remote Row".to_string()),
    };
    let rows_affected = client
        .execute(
            "INSERT INTO test VALUES ($1, $2, $3)",
            params!(data.id, data.ts, data.description.clone()),
        )
        .await?;
    assert_eq!(rows_affected, 1);

    let res: TestData = client
        .query_map_one("SELECT * FROM test WHERE id = $1", params!(data.id))
        .await?;
    assert_eq!(res.id, data.id);
    assert_eq!(res.ts, data.ts);
    assert_eq!(res.description, data.description);

    let rows_affected = client
        .execute("DELETE FROM test WHERE id = $1", params!(data.id))
        .await?;
    assert_eq!(rows_affected, 1);

    let res: Option<TestData> = client
        .query_map_one("SELECT * FROM test WHERE id = $1", params!(data.id))
        .await
        .ok();
    assert!(res.is_none());

    // transaction

    let sql = "INSERT INTO test VALUES ($1, $2, $3)";
    let now = Timestamp::now().as_second();
    let results = client
        .txn([
            (sql, params!(1001, now, "Transaction Data id 1001")),
            (sql, params!(1002, now, "Transaction Data id 1002")),
        ])
        // The first result returned is for the whole transaction commit
        .await?;
    assert_eq!(results.iter().len(), 2);

    for res in results {
        // each result in the returned vector is for
        // the single queries in the exact same order
        assert!(res.is_ok());
    }

    let data: Vec<TestData> = client
        .query_map("SELECT * FROM test WHERE id >= $1", params!(1001))
        .await?;
    assert_eq!(data.len(), 2);

    assert_eq!(data[0].id, 1001);
    assert_eq!(data[0].ts, now);
    assert_eq!(
        data[0].description.as_deref(),
        Some("Transaction Data id 1001")
    );

    assert_eq!(data[1].id, 1002);
    assert_eq!(data[1].ts, now);
    assert_eq!(
        data[1].description.as_deref(),
        Some("Transaction Data id 1002")
    );

    // batch
    let results = client
        .batch(
            r"
        DELETE FROM test WHERE id = 1001;
        DELETE FROM test WHERE id = 1002;
        ",
        )
        .await?;

    for res in results {
        let rows_affected = res?;
        assert_eq!(rows_affected, 1);
    }

    let data: Vec<TestData> = client
        .query_map("SELECT * FROM test WHERE id >= $1", params!(1001))
        .await?;
    assert_eq!(data.len(), 0);

    // The `*_hint` variants are local-only, like `query_as()` is.
    let res = client
        .query_map_hint::<TestData, _>("SELECT * FROM test", params!(), 10)
        .await;
    assert!(matches!(res, Err(Error::Config(_))));

    let res = client
        .query_as_hint::<TestData, _>("SELECT * FROM test", params!(), 10)
        .await;
    assert!(matches!(res, Err(Error::Config(_))));

    let res = client
        .query_raw_hint("SELECT * FROM test", params!(), 10)
        .await;
    assert!(matches!(res, Err(Error::Config(_))));

    log(format!("Test remote client {id} cache"));
    let key = "remote_key";
    let value = "remote Value";
    client
        .put(Cache::One, key, &value.to_string(), None)
        .await?;

    let v: String = client.get(Cache::One, key).await?.unwrap();
    assert_eq!(&v, value);

    client.delete(Cache::One, key).await?;

    let v: Option<String> = client.get(Cache::One, key).await?;
    assert!(v.is_none());

    log(format!("Test remote client {id} locks"));
    let lock = client.lock("remote").await?;

    let cl = client.clone();
    let handle = task::spawn(async move {
        let lock = cl.lock("remote").await?;
        Ok::<Lock, Error>(lock)
    });

    time::sleep(Duration::from_millis(100)).await;
    assert!(!handle.is_finished());

    drop(lock);
    let _lock_handle = handle.await??;

    Ok(())
}
