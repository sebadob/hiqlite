# Configuration

A node is configured from code, from a TOML file, or from env vars. All three are equal: the same
keys, the same validation. `hiqlite::REFERENCE_CONFIG` is the annotated key list with every
default, and `hiqlite generate-config` writes it into a file you can edit.

A full reference config can be found in the repo root: `REFERENCE_CONFIG.toml`

## Three ways

```rust, notest
// code
let config = NodeConfig {
    node_id: 1,
    nodes: vec![
        Node { id: 1, addr_raft: "10.0.0.1:8100".into(), addr_api: "10.0.0.1:8200".into() },
        Node { id: 2, addr_raft: "10.0.0.2:8100".into(), addr_api: "10.0.0.2:8200".into() },
        Node { id: 3, addr_raft: "10.0.0.3:8100".into(), addr_api: "10.0.0.3:8200".into() },
    ],
    secret_raft: "change-me-raft-secret".into(),
    secret_api: "change-me-api-secret".into(),
    ..Default::default()
};

// TOML
let config = NodeConfig::from_toml("hiqlite.toml", None, None, None).await?;

// env vars, from the process environment and a `.env` file
let config = NodeConfig::from_env();
```

Every key has a matching env var named `HQL_<KEY>`, except the encryption keys which are
`ENC_KEYS` and `ENC_KEY_ACTIVE`. `NodeConfig::from_env_all` reads a config file, then a file you
name, then the environment. The standalone server reads `$HOME/.hiqlite/hiqlite.toml` and lets env
vars override it; `--node-id` overrides the node id so one file serves every node.

## Node identity

- `node_id` - this node's id. Must appear in `nodes`.
- `nodes` - the full cluster list, every node, same order everywhere.
  Format: `id addr_raft addr_api [election_disable] [learner_only]`. A line that names both
  markers resolves to `learner_only`, and an unknown marker is a fatal config error, on purpose.
- `node_id_from` - `"k8s"` derives the node id from the pod name, so a StatefulSet needs one shared
  config. See `standalone-server.md`.
- `listen_addr_api`, `listen_addr_raft` - what the node binds. Defaults to all interfaces.
- `init_require_peers` - a node 1 without any Raft state never forms a new cluster alone, not even
  when no other node is reachable. Start all nodes together with it. See `getting-started.md`.
- `election_disable` and `learner_only` - the markers of a node line, not keys of their own. The
  first marks a node that never nominates itself, the second a node that joins as a learner and
  stays one, and `learner_only` wins a line naming both. See `topology.md`.

## Secrets

- `secret_raft` - authenticates cluster traffic.
- `secret_api` - authenticates API requests, including your client's.
- Minimum 16 characters each, and use different values. The API secret travels as
  `Authorization: Bearer <secret_api>`, so it lands in every proxy and request log if you let it.
  See `security.md`.
- `secret_metrics` - optional, authenticates the read-only `GET /metrics` and `GET /backup` only.
  At least 16 characters and different from `secret_api`, so a Prometheus scrape config never holds
  a secret that can modify the cluster. Without it, both answer `404`.
- `enc_keys`, `enc_key_active` - encryption for backups and for the dashboard. Mandatory when you
  enable backups, S3, or the dashboard. Keep every key you ever used in `enc_keys` as long as a
  backup made with it exists.

### Secrets file

`secrets_file` points at a second TOML file that mirrors the same table and holds only secret
values. In the main config, set any secret-bearing key to the sentinel `$SECRETS` and the value is
loaded from the file by key name. The secret-bearing keys are `secret_raft`, `secret_api`,
`secret_metrics`, `s3_key`, `s3_secret`, `enc_keys`, `enc_key_active`, `password_dashboard`.

This keeps the config diffable and reviewable, and lets you mount secrets the way your platform
does it: a file at `/run/secrets/hiqlite.toml`, a Kubernetes secret, a systemd credential.

## Storage

- `data_dir` - the node's directory. One node per directory, always. It holds the SQLite database,
  the Raft log, snapshots, cache files, and local backups.
- `filename_db` - the database file name inside it.
- `log_sync` - how the Raft log is flushed. `immediate` blocks until the data is on disk,
  `immediate_async` flushes without waiting, `interval_<ms>` flushes on a timer when buffers are
  dirty. Highest throughput is `interval`, highest safety is `immediate`. On a single node, use
  `immediate`: there is no peer to re-sync from.
- `wal_size` - the write-ahead log size budget, 8 MiB by default. A single log entry has to fit into
  one WAL file on its own, so this also caps the largest statement a node can accept. Existing files
  keep their size; a change applies from the next roll-over. Size it for the write rate: a node
  should roll over to a new file no more than every 30 s, and no more than five files should be
  around at any time.
- `logs_until_snapshot` - how many log entries accumulate before a snapshot. Higher values give
  write throughput and cost disk space and slower snapshot creation. Aim at the entries a node
  writes in about a minute, and tune it together with `wal_size`.
- `snapshot_in_place` - how a snapshot rebuild works, `true` by default. In place mutates the
  existing snapshot file directly, so the node never holds more than one snapshot file. It is best
  effort for resource usage: when the file is busy at rebuild time, most often because it is being
  sent to a peer, that rebuild produces a fresh copy instead. `false` always rebuilds on a fresh
  copy, so a send never waits for a rebuild, at the cost of two snapshot files and the copying time
  during each rebuild.
- `read_pool_size` - the node's local read connections, one per read actor thread. Writes use their
  own single connection, so this only sizes reads. A streaming query takes one of these threads for
  as long as you consume it, so a node runs at most `read_pool_size` streams at once.
  Default: one per core, at least 4 and at most 1024.
- `saturated_pool_threshold` - the queue wait at which the node logs that its read pool is
  saturated. The warning names which problem it is: one query holding a connection for a long time,
  with the time it ran, or more reads than connections, with how many are queued. A pool that stays
  saturated warns once every 10 seconds, not once per query. Default: 100ms.
- `slow_query_threshold` - the time a read may run on its connection before the node logs it as a
  slow query, naming the statement and never its parameters. Independent of
  `saturated_pool_threshold` and normally higher than it: one is how long a read waited for a
  connection, the other how long a read that got one took. A stream counts from its first row to its
  drop, the pauses of its consumer included, because its read actor is held for exactly that long.
  Default: 1s.
- `log_slow_queries` - log the statement text of a read that ran over `slow_query_threshold`. A
  statement built by the `sql!()` macros carries no value in it, and parameters never reach the log.
  A query typed into the dashboard is different: its values are inline in its text, so a slow
  dashboard query writes them into the log - the dashboard is a debugging tool and usually not part
  of a production deployment. Set it to `false` to keep statement text out of the log entirely. The
  saturation warning is unaffected, because it never names a statement. Default: true.
- `prepared_statement_cache_capacity` - how many prepared statements a connection keeps.
- `cache_storage_disk` - disk-backed caches (default) versus in-memory caches. See `caches.md`.

## Logging

- `log_statements` - log every SQL statement the node applies. Useful for a few hours of
  debugging, expensive to keep on.
- The node emits tracing spans and events. Your app installs the subscriber, so the format and the
  level are yours. The standalone server takes `-l debug|info|warn|error`.

## Rate limits

- `rate_limit_db_rps`, `rate_limit_db_burst`, `rate_limit_cache_rps`, `rate_limit_cache_burst`.
- These bound the write load you can put into the Raft. When your disk cannot keep up, the cluster
  starts missing heartbeats and leaders look dead while they are healthy. A limit that is slightly
  above your real peak is the cheapest stability you can buy. A burst of about 2x the `rps` is a
  sane start.

## Dashboard

- `password_dashboard` - the stored form of the dashboard password. `hiqlite generate-config -p`
  prints it.
- `insecure_cookie` - cookie settings for plain HTTP testing. Never in production.

## Backups

- `backup_cron` - when the automatic backup runs in the local time zone of the host, cron syntax
  with optional seconds and year. Day-of-week numbers follow standard cron: `0` and `7` are Sunday,
  `1` is Monday. When day of month and day of week are both set, a day matches if either one does;
  the first Sunday of a month is `0 0 3 * * Sun#1`.
- `backup_keep_for_local` - retention of the local copies on each node.
- `backup_file_prefix` - the prefix of every backup file name, `backup_node` by default. A backup
  is always `{backup_file_prefix}_{node_id}_{unix_ts}.sqlite`, and only names matching that shape of
  your own prefix are ever listed, cleaned up, and deleted. Set one per application when clusters
  share a bucket. See `backups.md`.
- `backup_keep_for` - retention of the encrypted copies on S3. S3 side only.
- `backup_restore_keep_previous` - `false` by default. On a restore, every node other than 1
  moves its state into `{data_dir}/pre_restore` instead of deleting it, and removes it once it is a
  member of the restored cluster. Opt-in, because until then every node needs as much additional
  disk space as its database, snapshots and logs take. See `disaster-recovery.md`.
- `s3_url`, `s3_bucket`, `s3_region`, `s3_key`, `s3_secret`, `s3_path_style` - all of these need
  the `s3` feature; without it backups stay on the local disk.
- `HQL_BACKUP_RESTORE` - env only, read at startup only. `s3:<object>` or `file:<path>`. Node 1
  applies the backup; every other node that sees the variable clears the state it knows and joins
  empty. Set it on all nodes for a full-cluster restore, and remove it once the cluster is alive. An
  `s3:` value on a build without the `s3` feature is refused at startup instead of being ignored.
  Apps with several instances in one process use `start_node_from_backup` and pass the source
  directly. See `disaster-recovery.md`.
- `HQL_BACKUP_SKIP_VALIDATION=true` - skips the integrity validation of a backup before it is
  applied, and lets you bring an existing plain SQLite file in as a restore source.
- See `backups.md` and `disaster-recovery.md`.

## Raft tuning

`NodeConfig::raft_config` is a `hiqlite::RaftConfig`. The defaults are tuned for a normal LAN and
they work. Touch these only when you know which number you are chasing: heartbeat and election
timing, snapshot policy, the maximum append-entries batch, and the cluster name. The snapshot policy
decides when a snapshot is created. `logs_until_snapshot` caps how big the log grows in between.

The heartbeat is the one timing value the config file exposes. `heartbeat_interval` in
`hiqlite.toml` (overwritten by `HQL_HEARTBEAT_INTERVAL`) sets it for both Raft groups, DB and
cache, and the election timeouts derive from it: the min is 2x the heartbeat and the max 2x the
min. The default heartbeat is 200 ms, which puts the defaults at min 400 ms and max 800 ms. The
interval is also the deadline of a heartbeat round trip. An answer that takes longer counts as a
failed heartbeat and the connection to that peer is re-established. Every other `raft_config`
number is a Rust field, not a key of `hiqlite.toml`. The TOML path builds them from
`NodeConfig::default_raft_config`, so you set them in code, on the `NodeConfig` you hand to
`start_node`.

`election_timeout_min` and `election_timeout_max` are the two numbers behind a leader change. A
follower that hears nothing from the leader starts an election only after the max plus a random
distance inside the min-to-max window has passed since its last contact, so with the defaults a
dead leader is noticed after 1.2 to 1.6 seconds, and the switchover itself completes in roughly
two seconds on a healthy LAN. The max alone is also how long a follower
refuses to vote for another candidate after its last contact with the leader, and that is what
rides out a slow machine. Silence longer than the max plus the window lets a follower campaign
and take the seat with nothing wrong beyond the timing. The width of the window spreads
candidates apart so they do not campaign at the same moment. All three follow
`heartbeat_interval` automatically (min 2x, max 2x the min), so raise the heartbeat on shared,
busy or far hardware and the whole timing moves with it. A higher timing also means a slower
takeover when a leader really dies. When you build the config in code, you can set the three
fields independently.

`api_batch_capacity` and `api_batch_linger_ms` decide how writes are collected on the leader. A
write that arrives while a batch is being built joins it, and the batch goes to the log store in one
shot: one append for the WAL, one result per write. The capacity is 4096 by default and the linger
is 0 ms, which means a batch is exactly what is already queued and no write ever waits for company.
A linger of a few milliseconds packs fuller batches on a hot write path and pays for it with that
much extra latency on a write that arrives at an idle leader.

Two of these are not timing, and they are easy to mix up. `enable_tick = false` pauses heartbeat
sending only. The switch that keeps a node from nominating itself is `enable_elect`, and that is
what the `election_disable` marker of a node line sets. See `geo-replication.md`.

`max_payload_entries` (128) is how many log entries one append to a follower carries. Replication
pipelines those appends, so a smaller batch is not a smaller amount of work in flight: it is more
appends, sent side by side, and a follower answers them as they arrive. The batch is the dial to
turn when a write's round trip is the cost you are chasing, which is the case on a far node and on
a hot write path. Measure it on your own link before you move it.

The limit counts entries and never bytes, so an append is as big as the entries the leader had
queued, and a transaction is a single entry of whatever size you give it. An append that is big
enough travels as one message, is collected and decoded as one message on the follower, and every
other message on that connection queues up behind it. The node logs a warning when an append goes over 8 MB. Keep your transactions small enough to stay out of that log.

## TLS

- `tls_auto_certificates` - generate self-signed certificates for Raft and API traffic. Clients
  connect with verification off: the traffic is encrypted without a PKI, but no peer is
  authenticated by its certificate, and plain HTTP API requests send `secret_api` over that
  connection. See `security.md` before you rely on it.
- `tls_raft_key`, `tls_raft_cert`, `tls_api_key`, `tls_api_cert` - your own certificates. Key and
  certificate must be given together.
- `tls_raft_danger_tls_no_verify`, `tls_api_danger_tls_no_verify` - accept certificates you did
  not issue. Testing and self-signed setups only.
- `webpki-roots` - baked-in root certificates for minimal containers with no OS trust store.
- See `security.md`.

## Health

- `health_check_delay` - a grace window right after start, during which a health check reports the
  node as healthy. It exists so a node that is still forming, joining, or catching up is not
  punished by probes. See `standalone-server.md`.
- `shutdown_delay` - the pause at the start of a graceful shutdown, 9500 ms by default and
  skipped on a single instance. `/ready` answers 503 from its first moment, so probes and load
  balancers stop routing to the node before it leaves or hands its leadership over.
    - Keep it at least one readiness check interval plus 1 s. A shorter delay lets a load balancer
      route requests to a node that is already shutting down, and those requests fail on the client
      side.
    - A cluster refuses to start with less than 3 s. A single instance ignores the value.
    - The whole shutdown is bounded by this delay plus 10.5 s for the teardown
      (`SHUTDOWN_TEARDOWN_BUDGET`), so keep the sum below the grace period of your orchestrator.

## Danger switches

These exist for rare, specific, single-node edge cases. They are not fixes for a stale node, or a
leader that will not settle.

- `HQL_DANGER_RAFT_STATE_RESET=true` - **CAUTION: only for a single node whose Raft log volume is
  corrupt and which has no healthy peer to re-sync from.** It deletes the Raft logs and the snapshots
  of both groups. It keeps your database file, and your cache content is gone. The way better
  alternative in a cluster is always to let the node re-sync: start it as a learner, let it catch
  up, promote it. Used on a node of a live cluster, this can leave you with an inconsistent cluster.
  It is env only, and it is named `DANGER` for a reason. See `disaster-recovery.md`.
- `HQL_DISABLE_COLD_RESTART_GUARD=true` - skips the version check that refuses a node from joining
  a cluster with older members. A testing switch. See `upgrades.md`.

## Validation

A broken config is fatal at startup and the node panics: an unknown flag in a node line, a node id
that is not in the list, secrets shorter than 16 characters, missing encryption keys when backups
or the dashboard are enabled, a data dir the node cannot write, a port that is taken, an
unparseable cron expression. These need a human fix, and a loud start is the fastest way to get one.
