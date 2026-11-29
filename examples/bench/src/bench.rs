use crate::{log, Cache, Options};
use chrono::Utc;
use hiqlite::macros::params;
use hiqlite::{Client, Error, Params, Row};
use serde::{Deserialize, Serialize};
use std::cmp::max;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::task;
use tokio::time::{sleep, Duration, Instant};

/// Matches our test table for this example.
/// serde derives are needed if you want to use the `query_as()` fn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entity {
    pub id: i64,
    pub ts: i64,
    pub name: String,
}

// This impl is needed for the more efficient and faster `query_map()`
impl From<&mut Row<'_>> for Entity {
    fn from(row: &mut Row<'_>) -> Self {
        Self {
            id: row.get("id"),
            ts: row.get("ts"),
            name: row.get("name"),
        }
    }
}

/// Cache puts that hit the rate-limit, counted across all concurrent generators. One log line per
/// hit would flood a rate-limited run, so the phase prints the total once.
static CACHE_BACKPRESSURE: AtomicUsize = AtomicUsize::new(0);

/// The backpressure hits since the last call, taken out so each phase prints its own total.
pub fn cache_backpressure() -> usize {
    CACHE_BACKPRESSURE.swap(0, Ordering::Relaxed)
}

pub async fn start_benchmark(client: Client, options: Options, remote: bool) -> Result<(), Error> {
    let data = prepare_data(&options);
    let concurrency = options.concurrency;
    let rows = options.rows;

    // make sure everything is clean
    client.execute("DELETE FROM _bench", params!()).await?;

    let elapsed = insert_concurrent(client.clone(), &options, data.clone(), false).await?;
    let per_second = rows * 1000 / max(elapsed as usize, 1);
    log(format!(
        "{rows} single INSERTs with concurrency {concurrency} took:\n{elapsed} ms \
        -> {per_second} inserts / s"
    ));

    // We only want to run transactional inserts without rate-limiting. This impl is very naive, and
    // it can easily crash everything for very high row counts.
    if options.db_rps.is_none() {
        // The batch sizes here heavily influence the WebSocket buffers. If we send batches of ~10k
        // queries at once, it is very fast, but the internal buffers will grow up to a size that can
        // hold these big messages.
        cleanup(&client).await?;
        let elapsed = insert_concurrent(client.clone(), &options, data.clone(), true).await?;
        let per_second = rows * 1000 / max(elapsed as usize, 1);
        log(format!(
            "{rows} transactional / batched INSERTs with concurrency {concurrency} \
            took:\n{elapsed} ms -> {per_second} inserts / s"
        ));
    }

    select_timings(client.clone(), remote).await?;

    let elapsed = put_cache(client.clone(), &options, data).await?;
    let per_second = rows * 1000 / max(elapsed as usize, 1);
    log(format!(
        "{rows} single cache PUTs with concurrency {concurrency} took:\n{elapsed} ms \
        -> {per_second} inserts / s (cache backpressure hits: {})",
        cache_backpressure()
    ));

    get_timings(client.clone()).await?;

    Ok(())
}

async fn insert_concurrent(
    client: Client,
    options: &Options,
    sets: Vec<Vec<Entity>>,
    with_txn: bool,
) -> Result<u128, Error> {
    let concurrency = options.concurrency;

    let mut handles = Vec::with_capacity(concurrency);
    let start = Instant::now();
    for set in sets {
        let client = client.clone();

        let handle = if with_txn {
            task::spawn(async move {
                let mapped: Vec<(&str, Params)> = set
                    .into_iter()
                    .map(|t| {
                        (
                            "INSERT INTO _bench (id, ts, name) VALUES ($1, $2, $3)",
                            params!(t.id, t.ts, t.name),
                        )
                    })
                    .collect();

                // One transaction with `rows / concurrency` statements is one log entry carrying
                // all of them, and the whole concurrency group fires at the same instant. The
                // statements per transaction are capped so the numbers do not multiply into a
                // single request of a few GB. `MAX_TXN_STATEMENTS` overrides the cap.
                let cap = std::env::var("MAX_TXN_STATEMENTS")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1000);

                for chunk in mapped.chunks(cap) {
                    for res in client.txn(chunk.to_vec()).await.unwrap() {
                        assert_eq!(res.unwrap(), 1);
                    }
                }
            })
        } else {
            task::spawn(async move {
                for entity in set {
                    let rows_affected = client
                        .execute(
                            "INSERT INTO _bench (id, ts, name) VALUES ($1, $2, $3)",
                            params!(entity.id, entity.ts, entity.name.clone()),
                        )
                        .await
                        .unwrap();
                    assert_eq!(rows_affected, 1);
                }
            })
        };

        handles.push(handle);
    }
    for handle in handles {
        handle.await?;
    }

    Ok(start.elapsed().as_millis())
}

async fn select_timings(client: Client, remote: bool) -> Result<(), Error> {
    let select = "SELECT * FROM _bench WHERE id = $1";

    let start = Instant::now();
    let _: Entity = client.query_map_one(select, params!(1)).await?;
    log(format!("SELECT a single row with a fresh connection and no cached prepared query using `query_map_one` took:\n{} micros", start.elapsed().as_micros()));

    log("SELECT a single row with a cached prepared statement using `query_map_one`:");
    for _ in 0..10 {
        let start = Instant::now();
        let _: Entity = client.query_map_one(select, params!(1)).await?;
        println!("{} micros", start.elapsed().as_micros());
    }

    if remote {
        log("Skipping `query_as_one` as it does only work with local clients");
    } else {
        log("SELECT a single row with a cached prepared statement using `query_as_one`:");
        for _ in 0..10 {
            let start = Instant::now();
            let _: Entity = client.query_as_one(select, params!(1)).await?;
            println!("{} micros", start.elapsed().as_micros());
        }
    }

    let start = Instant::now();
    let _: Vec<Entity> = client.query_map("SELECT * FROM _bench", params!()).await?;
    log(format!(
        "SELECT all rows using `query_map` took:\n{} micros",
        start.elapsed().as_micros()
    ));

    if remote {
        log("Skipping `query_as` as it does only work with local clients");
    } else {
        let start = Instant::now();
        let _: Vec<Entity> = client.query_as("SELECT * FROM _bench", params!()).await?;
        log(format!(
            "SELECT all rows using `query_as` took:\n{} micros",
            start.elapsed().as_micros()
        ));
    }

    Ok(())
}

async fn put_cache(
    client: Client,
    options: &Options,
    sets: Vec<Vec<Entity>>,
) -> Result<u128, Error> {
    let concurrency = options.concurrency;

    let mut handles = Vec::with_capacity(concurrency);
    let start = Instant::now();
    for set in sets {
        let client = client.clone();

        let handle = task::spawn(async move {
            for entity in set {
                // The cache layer rate-limits its Raft writes when a caller pushes harder than the
                // refill bucket allows. That is backpressure, not a failure, so we wait for the
                // bucket and retry. A phase that dropped these puts would measure a rate that never
                // happened, and one log line per hit floods the terminal, so the hits are counted
                // and printed once at the end of the phase.
                loop {
                    match client
                        .put(Cache::One, entity.name.clone(), &entity, Some(30))
                        .await
                    {
                        Ok(_) => break,
                        Err(Error::RateLimit(_)) => {
                            if CACHE_BACKPRESSURE.fetch_add(1, Ordering::Relaxed) == 0 {
                                log("cache put hit backpressure: rate-limit hit, later hits are
                                        counted and printed at the end of the phase"
                                    .to_string());
                            }
                            sleep(Duration::from_millis(100)).await;
                        }
                        Err(err) => {
                            log(format!("cache put failed: {err}"));
                            break;
                        }
                    }
                }
            }
        });

        handles.push(handle);
    }
    for handle in handles {
        handle.await?;
    }

    Ok(start.elapsed().as_millis())
}

async fn get_timings(client: Client) -> Result<(), Error> {
    let key = "Name 1";

    // The probe measures a cache GET, so the key it reads has to be there. The names of the cache
    // phase carry the row padding, and a run with fewer rows than its concurrency stores nothing,
    // so the probe brings its own entry instead of unwrapping a missing one.
    let entity = Entity {
        id: 1,
        ts: 1,
        name: key.to_string(),
    };
    client.put(Cache::One, key, &entity, None).await?;

    log("Cache GET for a single entry :");
    for _ in 0..10 {
        let start = Instant::now();
        let _: Entity = client
            .get(Cache::One, key)
            .await?
            .expect("the cache must hold the key of the timing probe");
        println!("{} micros", start.elapsed().as_micros());
    }

    Ok(())
}

async fn cleanup(client: &Client) -> Result<(), Error> {
    client.execute("DELETE FROM _bench", params!()).await?;
    Ok(())
}

fn prepare_data(options: &Options) -> Vec<Vec<Entity>> {
    let concurrency = options.concurrency;
    let rows = options.rows;

    let mut sets = Vec::with_capacity(concurrency);
    let mut idx = 0;
    for _ in 1..=concurrency {
        let set_size = rows / concurrency;
        let mut data = Vec::with_capacity(set_size);
        for _ in 0..set_size {
            // let mut id = Uuid::now_v7().as_bytes().to_vec();
            // id.push(i as u8);
            // `NAME_PAD_BYTES` pads `name` so a single insert becomes a fat log entry, which
            // lets us put the fat append frames into the single-insert phase on purpose.
            let pad = std::env::var("NAME_PAD_BYTES")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            data.push(Entity {
                id: idx,
                ts: Utc::now().timestamp(),
                name: format!("Name {idx}{}", "x".repeat(pad)),
            });
            idx += 1;
        }
        sets.push(data);
    }

    sets
}
