use crate::{Cache, log};
use hiqlite::{Client, Error};
use std::string::ToString;
use std::time::Duration;
use tokio::time;

pub const KEY: &str = "my key 1";
pub const VALUE: &str = "test value 123";

pub const KEY_2: &str = "my key 2";
pub const VALUE_2: &str = "test value 456";

/// A follower reads from its own state machine, which applies an entry only after the leader told
/// it about the commit, so it can lag behind the leader for a moment on a slow runner.
async fn follower_sees(client: &Client, key: &str, want: Option<&str>) -> Result<(), Error> {
    for _ in 0..100 {
        let v: Option<String> = client.get(Cache::One, key).await?;
        if v.as_deref() == want {
            return Ok(());
        }
        time::sleep(Duration::from_millis(10)).await;
    }
    let v: Option<String> = client.get(Cache::One, key).await?;
    assert_eq!(v.as_deref(), want);
    Ok(())
}

pub async fn test_cache(
    client_1: &Client,
    client_2: &Client,
    client_3: &Client,
) -> Result<(), Error> {
    log("Put a value into the cache");
    client_1
        .put(Cache::One, KEY, &VALUE.to_string(), None)
        .await?;

    log("Make sure all clients can read the cache value");

    let v: String = client_1.get(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE);

    follower_sees(client_2, KEY, Some(VALUE)).await?;
    follower_sees(client_3, KEY, Some(VALUE)).await?;

    log("Delete the value and make sure it's gone");
    client_1.delete(Cache::One, KEY).await?;

    let res: Option<String> = client_1.get(Cache::One, KEY).await?;
    assert!(res.is_none());

    follower_sees(client_2, KEY, None).await?;
    follower_sees(client_3, KEY, None).await?;

    log("Test cache TTL");
    let key = "key exp";
    let value = "some expiring value".to_string();
    client_1.put(Cache::One, key, &value, Some(1)).await?;
    client_1.put(Cache::Two, key, &value, Some(1)).await?;
    client_1.put(Cache::Three, key, &value, Some(1)).await?;

    let key_long = "key long exp";
    let value_long = "some other expiring value".to_string();
    client_1
        .put(Cache::One, key_long, &value_long, Some(3))
        .await?;

    // make sure it is still there for the next second
    time::sleep(Duration::from_millis(500)).await;
    let v: String = client_1.get(Cache::One, key).await?.unwrap();
    assert_eq!(v, value);
    let v: String = client_2.get(Cache::One, key).await?.unwrap();
    assert_eq!(v, value);
    let v: String = client_3.get(Cache::One, key).await?.unwrap();
    assert_eq!(v, value);

    let v: String = client_1.get(Cache::Two, key).await?.unwrap();
    assert_eq!(v, value);
    let v: String = client_2.get(Cache::Two, key).await?.unwrap();
    assert_eq!(v, value);
    let v: String = client_3.get(Cache::Two, key).await?.unwrap();
    assert_eq!(v, value);

    let v: String = client_1.get(Cache::Three, key).await?.unwrap();
    assert_eq!(v, value);
    let v: String = client_2.get(Cache::Three, key).await?.unwrap();
    assert_eq!(v, value);
    let v: String = client_3.get(Cache::Three, key).await?.unwrap();
    assert_eq!(v, value);

    // it should be gone shortly after the expiry
    time::sleep(Duration::from_millis(600)).await;
    let v: Option<String> = client_1.get(Cache::One, key).await?;
    assert!(v.is_none());
    let v: Option<String> = client_2.get(Cache::One, key).await?;
    assert!(v.is_none());
    let v: Option<String> = client_3.get(Cache::One, key).await?;
    assert!(v.is_none());

    let v: Option<String> = client_1.get(Cache::Two, key).await?;
    assert!(v.is_none());
    let v: Option<String> = client_2.get(Cache::Two, key).await?;
    assert!(v.is_none());
    let v: Option<String> = client_3.get(Cache::Two, key).await?;
    assert!(v.is_none());

    let v: Option<String> = client_1.get(Cache::Three, key).await?;
    assert!(v.is_none());
    let v: Option<String> = client_2.get(Cache::Three, key).await?;
    assert!(v.is_none());
    let v: Option<String> = client_3.get(Cache::Three, key).await?;
    assert!(v.is_none());

    // the 3-second value should still be there
    time::sleep(Duration::from_millis(1500)).await;
    let v: String = client_1.get(Cache::One, key_long).await?.unwrap();
    assert_eq!(v, value_long);
    let v: String = client_2.get(Cache::One, key_long).await?.unwrap();
    assert_eq!(v, value_long);
    let v: String = client_3.get(Cache::One, key_long).await?.unwrap();
    assert_eq!(v, value_long);

    // make sure the 3-second value is gone as well
    time::sleep(Duration::from_millis(3100 - 500 - 600 - 1500)).await;
    let v: Option<String> = client_1.get(Cache::One, key_long).await?;
    assert!(v.is_none());
    let v: Option<String> = client_2.get(Cache::One, key_long).await?;
    assert!(v.is_none());
    let v: Option<String> = client_3.get(Cache::One, key_long).await?;
    assert!(v.is_none());

    log("Test cache separation");
    client_1
        .put(Cache::One, KEY, &VALUE.to_string(), None)
        .await?;
    let v: String = client_1.get(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE);
    let v: Option<String> = client_1.get(Cache::Two, KEY).await?;
    assert!(v.is_none());
    let v: Option<String> = client_1.get(Cache::Three, KEY).await?;
    assert!(v.is_none());

    client_1
        .put(Cache::Two, KEY_2, &VALUE_2.to_string(), None)
        .await?;
    let v: String = client_1.get(Cache::Two, KEY_2).await?.unwrap();
    assert_eq!(&v, VALUE_2);
    let v: Option<String> = client_1.get(Cache::One, KEY_2).await?;
    assert!(v.is_none());
    let v: Option<String> = client_1.get(Cache::Three, KEY_2).await?;
    assert!(v.is_none());

    insert_test_value_cache(client_1).await?;

    #[cfg(feature = "counters")]
    counters(client_1).await?;

    log("Test get_remove");
    client_1
        .put(Cache::One, KEY, &VALUE.to_string(), None)
        .await?;
    let v: String = client_1.get_remove(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE);
    let v: Option<String> = client_1.get_remove(Cache::One, KEY).await?;
    assert!(v.is_none());
    // two raft writes happened above; give replication enough time before cross-node reads
    time::sleep(Duration::from_millis(200)).await;
    let v: Option<String> = client_2.get(Cache::One, KEY).await?;
    assert!(v.is_none());
    let v: Option<String> = client_3.get(Cache::One, KEY).await?;
    assert!(v.is_none());

    log("Test replace");
    let v: Option<String> = client_1
        .replace(Cache::One, KEY, &VALUE.to_string(), None)
        .await?;
    assert!(v.is_none());
    let v: Option<String> = client_1
        .replace(Cache::One, KEY, &VALUE_2.to_string(), None)
        .await?;
    assert_eq!(v.as_deref(), Some(VALUE));
    time::sleep(Duration::from_millis(200)).await;
    let v: String = client_2.get(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE_2);
    let v: String = client_3.get(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE_2);
    client_1.delete(Cache::One, KEY).await?;

    log("Test replace TTL: a replace without TTL must drop a previously registered expiry");
    client_1
        .put(Cache::One, KEY, &VALUE.to_string(), Some(1))
        .await?;
    let v: Option<String> = client_1
        .replace(Cache::One, KEY, &VALUE_2.to_string(), None)
        .await?;
    assert_eq!(v.as_deref(), Some(VALUE));
    time::sleep(Duration::from_millis(1500)).await;
    let v: String = client_1.get(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE_2);
    client_1.delete(Cache::One, KEY).await?;

    log("Test replace TTL: a replace with a TTL must expire the new value");
    client_1
        .put(Cache::One, KEY, &VALUE.to_string(), None)
        .await?;
    let v: Option<String> = client_1
        .replace(Cache::One, KEY, &VALUE_2.to_string(), Some(1))
        .await?;
    assert_eq!(v.as_deref(), Some(VALUE));
    time::sleep(Duration::from_millis(1500)).await;
    let v: Option<String> = client_1.get(Cache::One, KEY).await?;
    assert!(v.is_none());

    log("Test get_remove leaves no stale expiry behind a re-put");
    client_1
        .put(Cache::One, KEY, &VALUE.to_string(), Some(1))
        .await?;
    let v: String = client_1.get_remove(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE);
    // the removed value's expiry must not kill a re-put under the same key
    client_1
        .put(Cache::One, KEY, &VALUE_2.to_string(), Some(3))
        .await?;
    time::sleep(Duration::from_millis(1500)).await;
    let v: String = client_1.get(Cache::One, KEY).await?.unwrap();
    assert_eq!(&v, VALUE_2);
    time::sleep(Duration::from_millis(2500)).await;
    let v: Option<String> = client_1.get(Cache::One, KEY).await?;
    assert!(v.is_none());
    client_1.delete(Cache::One, KEY).await?;

    // restore the value the later health checks expect in `Cache::One`
    insert_test_value_cache(client_1).await?;

    Ok(())
}

pub async fn insert_test_value_cache(client: &Client) -> Result<(), Error> {
    log("Insert a test value to be able to test replication after self-healing");
    client
        .put(Cache::One, KEY, &VALUE.to_string(), None)
        .await?;
    client
        .put(Cache::Two, KEY_2, &VALUE_2.to_string(), None)
        .await?;

    Ok(())
}

/// The counter calls exist with the `counters` feature only, so the block that exercises them is
/// compiled with it.
#[cfg(feature = "counters")]
async fn counters(client_1: &Client) -> Result<(), Error> {
    log("Test Counters");
    let key = "counter1";
    client_1.counter_set(Cache::One, key, 13).await?;
    let v = client_1.counter_get(Cache::One, key).await?;
    assert_eq!(v.unwrap(), 13);
    let v = client_1.counter_get(Cache::Two, key).await?;
    assert!(v.is_none());

    client_1.counter_set(Cache::One, key, -17).await?;
    let v = client_1.counter_get(Cache::One, key).await?;
    assert_eq!(v.unwrap(), -17);

    let v = client_1.counter_add(Cache::One, key, 19).await?;
    assert_eq!(v, 2);

    let v = client_1.counter_add(Cache::One, key, -3).await?;
    assert_eq!(v, -1);
    Ok(())
}
