# Simple Insert Benchmark

This is a very simple "benchmark" to compare different configurations and setups. It's only purpose is to check for
improvements or degradations when the config or setup is changed.

This is almost only about insert performance, since it is the crucial factor with a Raft and SQLite. Reads are always
local (apart from consistent reads on purpose) and other existing network databases don't come even close to the speed
in that case.

All inserted data is prepared and kept in memory before the actual `INSERT`s start to influence the tests as little as
possible. For the same reason, statement logging is disabled as well.  
When data is inserted into a local cluster, it is being done from the leader node, which removes one additional network
round-trip for each insert. A way to decide between leader and follower may be implemented in the future to actually see
the difference.

We activate the `jemalloc` feature, which is quite a bit faster than glibc `malloc`. For cache performance, remember
that we use them in the disk-backed version and not purely in-memory. Disk-backed provides a lot more consistency and
can even rebuild the whole in-memory cache from the WAL + Snapshot on disk, which means even a restart does not make you
lose cached data. A pure in-memory version will be a lot faster though.

## Running Benchmarks

The most important thing: You should always run these in release mode. The results will be a lot different.

You can run benchmarks on a single node. A single node Raft "cluster" is absolutely valid. The benchmark uses `clap`
for argument parsing, and it should be pretty straight forward to use, but here are some examples:

**Single node with concurrency 1 and 1000 inserts:**

```
cargo run --release -- single -c 1 -r 1000
```

**3 node cluster with concurrency 2 and 10000 inserts:**

```
cargo run --release -- cluster -c 2 -r 10000
```

**3 node cluster with concurrency 16 and 100000 inserts:**

```
cargo run --release -- cluster -c 16 -r 100000
```

**3 node cluster with concurrency 64, 100000 inserts and a snapshot taken every 100000 inserts:**

```
cargo run --release -- cluster -c 64 -r 100000 -l 100000
```

The throughput you can achieve here depends highly on your disk and the snapshot threshold for logs.
The example runs with `-l 1000000` and a 64 MB WAL, which is the shape the throughput numbers in
`MEASUREMENTS.md` are measured on. Hiqlite itself defaults to a 8 MiB WAL and `logs_until_snapshot`
100_000, which is a sane balance for an application. Higher thresholds trade disk space for
throughput, and a very high one means a long snapshot and a long log purge when it happens.

The biggest gains can be made when you can batch inserts into transactions, as you can see from executing the benchmark.

## Tuning the Snapshot Threshold and the WAL Size

Both numbers are best derived from the write rate of a run, and the bench prints that rate. Start
from a run with the defaults, take the inserts per second it reports, and work from there.

- Aim for at most one snapshot per minute. `logs_until_snapshot` is a count of log entries, so the
  number is your entry rate times 60. A run at 200k inserts / s wants 12_000_000, a run at 20k
  wants 1_200_000.
- Aim for at most five WAL files around at any time, and a new file at most every 30 s. A WAL file
  is full of log entries, so the size is 30 s of your write volume in bytes. Measure it rather than
  guess it: `./stability_stats.sh` counts WAL roll-overs and WAL bytes from the `wal_no` counter of
  the node logs, and `WAL_SIZE_MB` moves it for the next run.
- Tune the two together, because the log a node keeps is the log since its last snapshot. A snapshot
  every minute and a new WAL every 30 s is what leaves a node two live files and room for the
  restart of a peer, and a threshold that is ten times too small is what makes a run spend its time
  copying the whole database.

## Mimicked Network Latency

The Raft socket writes of this example carry a 50 µs stall in each direction, which is what an
ordinary datacenter round trip costs. It is on by default, because a benchmark of a three node
cluster that pays no network price measures the loopback and not the cluster. The window of
unanswered requests, the heartbeat timeouts and the reorder buffer all behave differently at zero
latency, and the fast path of a pipelined stream is only visible when a round trip exists.

The stall is applied inside the socket write queue of the Raft transport, in both directions, on
every request and every answer. Turn it off to compare against the idealized case:

```bash
cargo run --release --no-default-features --features hiqlite/jemalloc -- cluster -c 128 -r 1000000
```

## Concurrent Replication Requests

The Raft transport is pipelined. A replication stream may keep several requests on its connection to a peer before
it waits for answers, and `HIQLITE_MAX_INFLIGHT_APPENDS` sets that window. The default is `8`, and the value is read
once at process start, so set it in the environment before you launch. It applies to each peer connection on its
own, and the unary RPCs of a group ride the same connection as its stream.

```bash
HIQLITE_MAX_INFLIGHT_APPENDS=16 cargo run --release -- cluster -c 128 -r 1000000
```

The value is a trade against your network, not a throughput dial. Every request inside the window is a request that
does not wait for an answer, so a slower network wants a bigger window: more requests in flight cover the round
trip, and the bandwidth stays used while a single round trip takes longer. A fast local network wants a small one,
because answers come back quickly, and a big window only moves work into the reorder buffer of the leader and
delays the heartbeats that ride the same connection.

The numbers are in `MEASUREMENTS.md`. On this machine, with the latency switched off, window `1` is
the fastest of the values we swept. With the 50 µs stall per direction that this example enables by
default, window `8` is the peak and `16` and `32` collapse:

```bash
cargo run --release --no-default-features --features hiqlite/jemalloc -- cluster -c 128 -r 1000000
```

We keep `8` as the default. It is the value that behaves in both setups, and a real slow network is not measured
yet.

## Rate-Limiting

Hiqlite comes with rate-limiting for all Raft-write actions. This means things like cache PUTs or `.execute*` calls,
everything that writes to the Raft, is being rate-limited. All reads are local (apart from consistent queries), and they
are not affected by this.

By setting appropriate rate-limits for your deployment, which depends on lots of factors like disk IOPS and throughput,
CPU and memory, speed, and so on, you can guarantee that your cluster will always stay stable, not matter how high
requests might spike.

It will not be 100% exactly the value you specify. It might get slightly higher. In additional to the rate-limiting
bucket, there are 2 small overflow buffers in case the limit was hit. When this happens, the call will await the next
refill-tick, as long as the buffer is not full. If it is, an error will be returned immediately to guarantee cluster
stability and avoid increased memory usage.

You can test rate-limiting with this example as well, e.g.:

```bash
cargo run --release -- single -c 1 -r 1000 \
    --cache-rps 100 \
    --cache-burst 200 \
    --db-rps 100 \
    --db-burst 200 
```

```bash
cargo run --release -- cluster -c 64 -r 1000000 \
    --cache-rps 20000 \
    --db-rps 20000
```

Rate limits in this example come from its flags only. No flag is unlimited, `--cache-rps 0` is
unlimited, `--cache-rps 20000` is 20k writes per second with the burst defaulting to the same number,
and `--db-rps` and `--db-burst` do the same for the DB layer. The limits of `hiqlite.toml` at the repo
root are overwritten right after that file is parsed, so a run that sets nothing measures the machine.
When a limit is active the run says so once at startup:

```
Rate limits for this run: cache 20000 rps, 20000 burst, db none
```

A cache phase that pushes past a limit is not a failure. The Raft layer answers `RateLimit`, the
benchmark backs off and retries until the bucket refills, so the phase measures the rate the limiter
allows and not the rate the caller asked for.

```
200000 single cache PUTs with concurrency 128 took:
702 ms -> 284900 inserts / s
```

With a 50k limit in place the same machine lands near 65k puts / s, so a cache rate that sits on your
configured rps means you measured the limit and not the disk.

> Note: When you test with rate-limiting, the transactional inserts in this basic benchmark are disabled.
> The reason is that you might want to test for stability with a very high number of rows to insert, so that the test
> runs for multiple minutes, maybe. The current transactional insert tests are built in a way that they would exceed
> WAL sizes very quickly.
>
> Also, when you rate-limit too heavily, it might happen that the cache GET tests fail after insert, simply because
> they expired.

### CAUTION

**This rate-limiting is not enforced on a global level in the current leader node!**

Each client has its own rate-limiter. This is crucial. If the leader enforced it, all limited requests would need to
travel through the network only for getting limited. This means if you have a traffic spike that your deployment cannot
handle, it would still flood the network. Instead, each client enforces this locally BEFORE sending out any network
requests. At the same time, this means if you limit to e.g. 100 RPS while having a 3-node cluster, it will effectively
mean ~300 RPS for the whole cluster (assuming even load balancing).

### Note

Heartbeats travel on a connection of their own per peer and Raft group, apart from the socket that
replicates, so a huge amount of concurrent INSERTs cannot delay one any more. A run does not need
wider `heartbeat_interval`, `election_timeout_min` and `election_timeout_max` values to survive its
own write load. A leader that loses its seat under load is a bug, and `STALL_FINDINGS.md` is the
record of the one that used to do exactly that.
