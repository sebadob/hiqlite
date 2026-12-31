use crate::tls::ServerTlsConfig;
use crate::{
    Error, MAX_READ_POOL_SIZE, Node, NodeId, NodeMarker, NodeMarkers, default_read_pool_size,
};
use openraft::SnapshotPolicy;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::env;
use std::time::Duration;
use tracing::{debug, warn};

#[cfg(feature = "backup")]
use crate::backup;

#[cfg(feature = "dashboard")]
use crate::dashboard::DashboardState;

use crate::helpers::parse_duration;
pub use openraft::Config as RaftConfig;

/// This is an embedded reference config TOML file. It contains a few templating placeholders, but
/// is a perfect start if you want to generate a custom config on disk.
///
/// Available placeholders are:
/// - `{{ DATA_DIR }}`
/// - `{{ SECRET_RAFT }}`
/// - `{{ SECRET_API }}`
/// - `{{ ENC_KEY }}`
/// - `{{ ENC_KEY_ACTIVE }}`
/// - `{{ PASSWORD_DASHBOARD }}`
#[cfg(feature = "config-embed")]
pub static REFERENCE_CONFIG: &str = include_str!("../../REFERENCE_CONFIG.toml");

/// The default of [`NodeConfig::shutdown_delay`].
pub const DEFAULT_SHUTDOWN_DELAY: Duration = Duration::from_millis(9500);

/// The smallest [`NodeConfig::shutdown_delay`] a cluster node accepts. Below it, a load balancer
/// with any realistic readiness check interval keeps routing requests to a node that is already
/// leaving.
pub const MIN_CLUSTER_SHUTDOWN_DELAY: Duration = Duration::from_secs(3);

/// The default Raft heartbeat interval, and the base the default election timeouts derive from.
/// The min election timeout is 2x this interval and the max 2x the min, see
/// [`NodeConfig::default_raft_config`]. Applies to both Raft groups, DB and cache.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(200);

/// The time a graceful shutdown gets for its ordered teardown after [`NodeConfig::shutdown_delay`]:
/// leaving the in-memory cache cluster, handing the leadership over and stopping both Raft groups.
/// `Client::shutdown()` and `ShutdownHandle::wait()` give up after the delay plus this budget, so
/// with the default delay the whole shutdown stays bounded by 20 s.
pub const SHUTDOWN_TEARDOWN_BUDGET: Duration = Duration::from_millis(10_500);

#[derive(Debug)]
pub struct RateLimitConfig {
    pub rps: u32,
    pub burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            rps: 100_000,
            burst: 200_000,
        }
    }
}

/// The `enc_keys` argument of `NodeConfig::from_toml` and `NodeConfig::from_toml_table`, in every
/// feature set: the real keys where the features compile encryption keys in, and a placeholder that
/// only ever accepts `None` where they do not. A caller passes the same four arguments everywhere,
/// no matter which features its build has.
#[cfg(any(feature = "s3", feature = "dashboard"))]
pub type EncKeysArg = Option<cryptr::EncKeys>;
#[cfg(not(any(feature = "s3", feature = "dashboard")))]
pub type EncKeysArg = Option<()>;

/// The main Node config.
///
/// Most default values are good for internal, fast networks. If you have a slow or unstable
/// network, you might want to tune the `RaftConfig`, or set the `heartbeat_interval` config key,
/// which derives the election timeouts from the heartbeat. However, you should never adjust the
/// `max_in_snapshot_log_to_keep`, because this will play a crucial role if you need to restore
/// from a backup in case of disaster recovery.
// The flags are the flat `[hiqlite]` TOML keys 1:1 - `log_statements`, `cache_storage_disk`,
// `insecure_cookie`, `init_require_peers` - and each is read on its own path.
// Grouping them into enums would move those keys and break existing config files, so the flat
// shape stays. The two node line markers `election_disable` and `learner_only` are not part of
// that set: they come from the `nodes` list and live in the `markers` of a config.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub struct NodeConfig {
    /// The `node_id` defines which entry from the `nodes` is "this node"
    pub node_id: NodeId,
    /// All Raft member nodes
    pub nodes: Vec<Node>,
    /// Listen address for the API Server
    pub listen_addr_api: Cow<'static, str>,
    /// Listen address for the Raft Server
    pub listen_addr_raft: Cow<'static, str>,
    /// The directory where the replication log, database and snapshots should be stored.
    /// It must exist and be writable, unless you build with the `in-memory-snapshots`
    /// feature and run a pure cache-only node (no SQLite) with `cache_storage_disk = false`:
    /// that combination keeps everything in-memory and never touches `data_dir`.
    pub data_dir: Cow<'static, str>,
    /// If the SQLite should be written to disk, provide a filename here.
    /// It is recommended to leave it set to None if your DB size fits fully into memory, and
    /// you can afford this. No data will be lost with an in-memory DB because Raft logs and
    /// snapshots are always persisted and the in-memory DB can be rebuilt quickly after a restart.
    pub filename_db: Cow<'static, str>,
    /// How a snapshot rebuild replays the Raft log window that is missing behind the snapshot.
    ///
    /// `true` (default) rebuilds **in place**: the existing snapshot file is mutated directly, so
    /// the node never holds more than one snapshot file.  The rebuild is crash-safe by
    /// construction - every entry commits its data and its metadata in one transaction, so a crash
    /// mid-rebuild leaves the file at its last committed entry with matching metadata.
    ///
    /// In place is best effort for resource usage: when the snapshot is being sent to a peer while
    /// the rebuild runs, that rebuild produces a fresh copy instead of mutating the file under the
    /// send.  A send that starts during a rebuild waits the seconds the rebuild takes and then
    /// streams the finished file.
    ///
    /// `false` rebuilds on a **fresh copy** every time: the current snapshot file is copied to a
    /// new file first and the replay runs on that copy.  A file that may be streamed to a peer is
    /// never touched, so no send ever waits, but the node holds two snapshot files for the duration
    /// of the rebuild - double the snapshot storage, plus the cost of copying the file.
    ///
    /// In place is the default because it saves the extra storage and copying in the common case.
    /// Pick `false` when every send must run without ever waiting for a rebuild and the extra
    /// storage is affordable.
    ///
    /// default: true
    pub snapshot_in_place: bool,
    /// Enables statement logging or the SQL writer
    pub log_statements: bool,
    /// The internal cache size for prepared statements. The default is `1024` which could be
    /// reduced in very heavily memory-constrained environments.
    pub prepared_statement_cache_capacity: usize,
    /// The count of the node's local read connections, one per read actor thread.
    ///
    /// A read actor is one OS thread that owns its connection: a query is prepared, run and
    /// mapped on that thread, and its prepared statement cache, its page cache and its
    /// read-only handle stay warm for the whole life of the node.  A count above the core
    /// count buys nothing, because that many queries are the most the node can run at once.
    ///
    /// Streaming queries share this capacity: a node runs at most `read_pool_size` of them, and
    /// a stream you do not consume parks its actor until you drop it.
    ///
    /// Keep in mind that this is only used for reads and writes will
    /// travel through the Raft and have their own dedicated connection.
    ///
    /// default: one per core, at least 2 and at most 1024
    pub read_pool_size: usize,
    /// The queue wait at which a local read counts as waiting for a connection, and the node logs
    /// that its read pool is saturated.
    ///
    /// A local read goes onto the queue of the `read_pool_size` read actors and waits there for one
    /// to be free.  Nothing outside that queue can see the wait - the send itself resolves as soon
    /// as the queue has a slot - so the actor is the only place it is measurable, and the warning
    /// carries it: the wait, how many reads are queued behind it, and how long this connection's
    /// previous query ran.  That last number is what separates the two cases: one query holding a
    /// connection, or more reads than connections.
    ///
    /// default: 100ms
    pub saturated_pool_threshold: Duration,
    /// The time a local read may run on its connection before the node logs it as a slow query.
    ///
    /// Independent of `saturated_pool_threshold`, and normally higher than it: one measures how
    /// long a read waited for a connection, the other how long a read that got one took.  A query
    /// between the two thresholds is still named, because the saturation warning carries the
    /// runtime of the query that made the other reads wait.
    ///
    /// A stream is measured from its first row to its drop, the pauses of its consumer included,
    /// because its actor is held for exactly that long.  A stream you consume slowly is therefore
    /// logged like a query that ran that long, and it blocks its connection just as long.
    ///
    /// default: 1s
    pub slow_query_threshold: Duration,
    /// Log the statement text of a read that ran longer than [`Self::slow_query_threshold`].
    ///
    /// The statement is all the warning has to be actionable, and a statement built by the
    /// `sql!()` macros carries no value in it - parameters never reach the log.  A query typed into
    /// the dashboard is different: its values are inline in its text, so a slow dashboard query
    /// writes them into the log.  The dashboard is a debugging tool and usually not part of a
    /// production deployment.  Set this to `false` to keep statement text out of the log entirely;
    /// the saturation warning is unaffected, because it never names a statement.
    ///
    /// default: true
    pub log_slow_queries: bool,
    /// When Raft logs should be synced to disk.
    ///
    /// - `Immediate` fsyncs the WAL before the Raft is told the append finished, so an
    ///   acknowledged write is on disk. Very huge impact on performance, but highest degree of
    ///   consistency, especially important for a single node "cluster".
    /// - `ImmediateAsync` tells the Raft the append finished after starting the writeback without
    ///   waiting for it (`sync_file_range` on Linux, `msync(MS_ASYNC)` elsewhere). Entries are
    ///   typically on disk within milliseconds, but there is no hard bound, because the device
    ///   write cache is not flushed. As long as the kernel does not crash, your data is safe, even
    ///   if the app crashes.
    /// - `IntervalMillis(ms)` (default with 200) acknowledges the same way and flushes the WAL from
    ///   a ticker every X `ms` milliseconds. This is the best compromise for HA clusters between
    ///   performance and consistency. Data is fsync'ed every 200ms (by default) and kept in kernel
    ///   buffers in between. If your app crashes, your data is safe. If your full kernel crashes,
    ///   it might not. However, when you run a HA cluster, anything that got lost in the last 200ms
    ///   can be synced from another node on the next startup.
    ///
    /// The two async levels trade durability for throughput: a power loss or a kernel panic can
    /// drop entries the cluster already acknowledged, and that loss is not confined to the node
    /// that crashed. If a leader and one follower hold an entry in the page cache, the leader
    /// commits it and answers the client, and the leader then power-cycles without it, a third
    /// node whose log ends before that entry can win the next election and truncate it from the
    /// follower. The acknowledged write is gone cluster-wide, and no member can re-sync it.
    /// Pick `Immediate` when acknowledged writes have to survive a power loss.
    ///
    /// default: `IntervalMillis(200)`
    pub wal_sync: hiqlite_wal::LogSync,
    /// Maximum WAL size in bytes.
    ///
    /// Do not set too low, because entries that do not fit inside a single WAL file will create a
    /// panic by default. WAL files do not grow. They will have this fixed size all the time. Set
    /// to a reasonable size that matches queries. Optimal is if you have five WAL files around at
    /// most, and a new file at most every 30 s (after log roll-over).
    ///
    /// A single log entry must fit into one WAL file on its own, so this also caps the largest
    /// statement a node can accept. Files written before a size increase keep their size; the new
    /// one applies to the next roll-over.
    ///
    /// default: `8 * 1024 * 1024` (8 MiB)
    pub wal_size: u32,
    /// Set to `true` to store the cache WAL + Snapshots on disk instead of keeping them in memory.
    /// The Caches themselves will always be in-memory only. The default is `true`, which will
    /// effectively reduce the total memory used, because otherwise the WAL + Snapshot in memory
    /// would be duplicate data. WAL + Snapshots on disk should basically always be used, because
    /// it does not require a complete cluster re-join and snapshot + WAL sync after a restart, and
    /// make the Cache persistent, as then in-memory Caches will be rebuilt from disk.
    ///
    /// Keep in mind that the in-memory WAL storage is roughly 4 times faster than the one on disk,
    /// even with memory mapped WAL files (depending on your disk of course).
    ///
    /// With the opt-in `in-memory-snapshots` feature, a pure cache-only deployment (no SQLite)
    /// using `false` additionally keeps Cache Snapshots in-memory, so `data_dir` is never used
    /// and does not need to exist. Without that feature, Snapshots are still written to
    /// `data_dir` (the default), which streams them efficiently but requires the directory.
    ///
    /// CAUTION: There is a known bug in the Raft that can lead to a Raft cluster lock up after
    /// a pure in-memory member (value set to `false`) crashes or is being force-killed, before it
    /// had a chance to leave the cluster cleanly before shutdown! This bug will be fixed in the
    /// future.
    #[cfg(feature = "cache")]
    pub cache_storage_disk: bool,
    /// The internal Raft config. This must be the same on each node.
    /// You will get good defaults with `NodeConfig::default_raft_config(_)`.
    ///
    /// The `heartbeat_interval` config key (TOML) or `HQL_HEARTBEAT_INTERVAL` (env) sets the
    /// heartbeat on this config for both Raft groups and derives the election timeouts from it
    /// (min 2x the interval, max 2x the min). When you build the config programmatically, set
    /// the three fields directly.
    pub raft_config: RaftConfig,
    /// Specific TLS certificates for the Raft traffic. Overwrites `tls_auto_certificates`.
    pub tls_raft: Option<ServerTlsConfig>,
    /// Specific TLS certificates for the API traffic. Overwrites `tls_auto_certificates`.
    pub tls_api: Option<ServerTlsConfig>,
    /// Secret for all Raft internal messages - at least 16 characters long
    pub secret_raft: String,
    /// Secret for Raft management and DB API - at least 16 characters long
    pub secret_api: String,
    /// Secret for the read-only `GET /metrics` (Prometheus) and `GET /backup` (JSON) endpoints - at
    /// least 16 characters long, and different from `secret_api`. It only grants reading them, so
    /// it can live in a scrape config that never sees `secret_api`. `None` disables both.
    pub secret_metrics: Option<String>,
    /// The Encryption Keys used for Backups and Dashboard cookies
    #[cfg(any(feature = "s3", feature = "dashboard"))]
    pub enc_keys: cryptr::EncKeys,
    /// auto-backup configuration
    #[cfg(feature = "backup")]
    pub backup_config: backup::BackupConfig,
    #[cfg(feature = "backup")]
    pub backup_keep_for_local: Duration,
    /// The prefix of every backup file name. A backup is always written as
    /// `{prefix}_{node_id}_{unix_ts}.sqlite`, on the local disk and in the S3 bucket.
    ///
    /// Set one prefix per application when several Hiqlite clusters share a single bucket: the
    /// cleanup jobs only ever delete files matching this exact shape, so clusters with different
    /// prefixes can never delete each other's backups, and objects that are not a Hiqlite backup
    /// at all are never touched.
    ///
    /// default: `backup_node`
    #[cfg(feature = "backup")]
    pub backup_file_prefix: Cow<'static, str>,
    /// On a backup restore, every node other than 1 deletes its state before it joins the restored
    /// cluster. With this set, it moves the state into `{data_dir}/pre_restore` instead, and only
    /// removes it once it is a member of the restored cluster. If node 1 fails to apply the
    /// backup, the previous state of the other nodes is then still there.
    ///
    /// The old state stays on disk next to the state the node receives from the restored cluster.
    /// This needs as much additional disk space as the database, its snapshots and logs take, on
    /// every node, until the node joined.
    ///
    /// default: `false`
    #[cfg(feature = "backup")]
    pub backup_restore_keep_previous: bool,
    /// If an `S3Config` is given, it will be used to push backups to the S3 bucket. feature `s3`
    #[cfg(feature = "s3")]
    pub s3_config: Option<std::sync::Arc<crate::s3::S3Config>>,
    /// Set the password for the integrated dashboard. Must be given as argon2id hash. feature `dashboard`
    #[cfg(feature = "dashboard")]
    pub password_dashboard: Option<String>,
    /// If `true`, insecure cookies will be created for the Dashboard. NEVER use this in production,
    /// only for local testing!
    #[cfg(feature = "dashboard")]
    pub insecure_cookie: bool,
    /// The initial delay until which the "true" health will be returned. A delay at the start is
    /// necessary to solve a chicken-and-egg problem when cold starting cluster which depend on
    /// health checks.
    pub health_check_delay: Duration,
    /// The pause at the start of a graceful shutdown, before the node leaves or hands over its
    /// leadership. `/ready` answers 503 during it, so load balancers and Kubernetes readiness
    /// probes stop routing to this node before it goes away. Skipped on a single instance. The
    /// whole shutdown is bounded by this delay plus [`SHUTDOWN_TEARDOWN_BUDGET`], so keep the sum
    /// below the grace period your orchestrator gives the process.
    ///
    /// Keep it at least one readiness check interval plus 1 s: a shorter delay lets a load
    /// balancer route requests to a node that is already shutting down, and those requests fail
    /// on the client side. A cluster node needs at least [`MIN_CLUSTER_SHUTDOWN_DELAY`].
    ///
    /// default: 9.5 s
    ///
    pub shutdown_delay: Duration,
    /// The [`NodeMarker`] of every node line that carries one, keyed by node id.
    ///
    /// A node line that names both markers resolves to [`NodeMarker::LearnerOnly`], because it is
    /// the more restrictive one: a learner never nominates itself, never votes, and can never lead,
    /// so [`NodeMarker::ElectionDisable`] would only repeat for it what a Learner already is.
    ///
    /// `ElectionDisable` sets `raft_config.enable_elect` to `false` for this node during config
    /// parsing, see [`Self::apply_election_disable`]. `LearnerOnly` keeps a newly joining node a
    /// learner through the startup reconciliation: it replicates, it serves reads, it never votes.
    /// It does not demote an existing voter, and [`Client::promote_node`](crate::Client::promote_node)
    /// makes it one when it is caught up.
    ///
    /// Like `election_disable`, the marker is a node line value only - it is deliberately not a
    /// field of [`Node`], because that type is serialized into the Raft logs and its bytes must
    /// stay compatible. A node that changes its election state at runtime reverts to this config
    /// value when it restarts.
    pub markers: NodeMarkers,
    /// If `true`, a node 1 without any Raft state never forms a new cluster while none of the
    /// other nodes is reachable. By default it does so after 10 seconds, because a fresh cluster
    /// started one node after the other looks like that. A node 1 that lost its data during a
    /// full outage looks exactly the same though, and forming a new cluster then splits it off
    /// from the data the other nodes still hold.
    ///
    /// With this set, all nodes must be started together (e.g. `podManagementPolicy: Parallel`),
    /// and recovering a cluster from node 1 alone needs it to be unset for that start.
    pub init_require_peers: bool,
    /// To guarantee the stability of your Raft cluster no matter how high requests might spike,
    /// you can set rate-limits.
    #[cfg(feature = "cache")]
    pub rate_limit_cache: Option<RateLimitConfig>,
    /// To guarantee the stability of your Raft cluster no matter how high requests might spike,
    /// you can set rate-limits.
    #[cfg(feature = "sqlite")]
    pub rate_limit_db: Option<RateLimitConfig>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            node_id: 0,
            nodes: vec![],
            listen_addr_api: "0.0.0.0".into(),
            listen_addr_raft: "0.0.0.0".into(),
            data_dir: "data".into(),
            filename_db: "hiqlite.db".into(),
            snapshot_in_place: true,
            log_statements: false,
            prepared_statement_cache_capacity: 1024,
            read_pool_size: default_read_pool_size(),
            saturated_pool_threshold: Duration::from_millis(100),
            slow_query_threshold: Duration::from_secs(1),
            log_slow_queries: true,
            wal_sync: hiqlite_wal::LogSync::IntervalMillis(200),
            wal_size: 8 * 1024 * 1024,
            #[cfg(feature = "cache")]
            cache_storage_disk: true,
            raft_config: Self::default_raft_config(100_000),
            tls_raft: None,
            tls_api: None,
            secret_raft: String::default(),
            secret_api: String::default(),
            secret_metrics: None,
            #[cfg(any(feature = "s3", feature = "dashboard"))]
            enc_keys: cryptr::EncKeys::default(),
            #[cfg(feature = "backup")]
            backup_config: backup::BackupConfig::default(),
            #[cfg(feature = "backup")]
            backup_keep_for_local: Duration::from_hours(3 * 24),
            #[cfg(feature = "backup")]
            backup_file_prefix: backup::DEFAULT_BACKUP_FILE_PREFIX.into(),
            #[cfg(feature = "backup")]
            backup_restore_keep_previous: false,
            #[cfg(feature = "s3")]
            s3_config: None,
            #[cfg(feature = "dashboard")]
            password_dashboard: None,
            #[cfg(feature = "dashboard")]
            insecure_cookie: false,
            health_check_delay: Duration::from_secs(30),
            shutdown_delay: DEFAULT_SHUTDOWN_DELAY,
            init_require_peers: false,
            markers: NodeMarkers::default(),
            #[cfg(feature = "cache")]
            rate_limit_cache: None,
            #[cfg(feature = "sqlite")]
            rate_limit_db: None,
        }
    }
}

impl NodeConfig {
    #[must_use]
    pub fn from_env() -> Self {
        dotenvy::dotenv().ok();
        Self::from_env_parse()
    }

    ///
    /// # Panics
    ///
    /// If the given env file cannot be read.
    #[must_use]
    pub fn from_env_file(filename: &str) -> Self {
        dotenvy::from_filename(filename).expect("env file to parse does not exist");
        Self::from_env_parse()
    }

    /// Tries to build up the config from the following sources in order:
    /// 1. read from `./config`
    /// 2. read from given `filename`
    /// 3. read from env vars
    pub fn from_env_all(filename: &str) -> Self {
        if dotenvy::from_filename("hiqlite.env").is_err() {
            debug!("config file './hiqlite.env' not found");
        }
        if dotenvy::from_filename_override(filename).is_err() {
            debug!("config file '{filename}' not found");
        }
        dotenvy::dotenv_override().ok();
        Self::from_env_parse()
    }

    fn from_env_parse() -> Self {
        let env_from = env::var("HQL_NODE_ID_FROM").unwrap_or_else(|_| String::default());
        let node_id = if env_from == "k8s" {
            Self::node_id_from_hostname()
        } else {
            env::var("HQL_NODE_ID")
                .expect("Node ID not found")
                .parse::<u64>()
                .expect("Cannot parse HQL_NODE_ID to u64")
        };

        let listen_addr_api = Cow::from(
            env::var("HQL_LISTEN_ADDR_API")
                .as_deref()
                .unwrap_or("0.0.0.0")
                .to_string(),
        );
        let listen_addr_raft = Cow::from(
            env::var("HQL_LISTEN_ADDR_RAFT")
                .as_deref()
                .unwrap_or("0.0.0.0")
                .to_string(),
        );

        #[cfg(feature = "cache")]
        let cache_storage_disk = env::var("HQL_CACHE_STORAGE_DISK")
            .as_deref()
            .unwrap_or("true")
            .parse::<bool>()
            .expect("Cannot parse HQL_CACHE_STORAGE_DISK as bool");

        let logs_keep = env::var("HQL_LOGS_UNTIL_SNAPSHOT")
            .as_deref()
            .unwrap_or("100000")
            .parse::<u64>()
            .expect("Cannot parse HQL_LOGS_UNTIL_SNAPSHOT to u64");
        let heartbeat_interval = env::var("HQL_HEARTBEAT_INTERVAL")
            .ok()
            .as_deref()
            .map_or(DEFAULT_HEARTBEAT_INTERVAL, |v| {
                parse_duration(v).expect("Cannot parse HQL_HEARTBEAT_INTERVAL as Duration")
            });
        #[cfg(feature = "backup")]
        let backup_keep_for_local = env::var("HQL_BACKUP_KEEP_FOR_LOCAL")
            .ok()
            .as_deref()
            .map_or(Duration::from_hours(3 * 24), |v| {
                parse_duration(v).expect("Cannot parse HQL_BACKUP_KEEP_FOR_LOCAL as Duration")
            });

        #[cfg(feature = "dashboard")]
        let insecure_cookie = env::var("HQL_INSECURE_COOKIE")
            .as_deref()
            .unwrap_or("false")
            .parse::<bool>()
            .expect("Cannot parse HQL_INSECURE_COOKIE as bool");

        #[cfg(feature = "cache")]
        let rate_limit_cache = {
            if let Some(rps) = env::var("HQL_RL_CACHE_RPS").as_deref().ok().map(|v| {
                v.parse::<u32>()
                    .expect("Cannot parse HQL_RL_CACHE_RPS as u32")
            }) {
                let burst = env::var("HQL_RL_CACHE_BURST").as_deref().ok().map(|v| {
                    v.parse::<u32>()
                        .expect("Cannot parse HQL_RL_CACHE_BURST as u32")
                });
                Some(RateLimitConfig {
                    rps,
                    burst: burst.unwrap_or(rps),
                })
            } else {
                None
            }
        };

        #[cfg(feature = "sqlite")]
        let rate_limit_db = {
            if let Some(rps) = env::var("HQL_RL_DB_RPS")
                .as_deref()
                .ok()
                .map(|v| v.parse::<u32>().expect("Cannot parse HQL_RL_DB_RPS as u32"))
            {
                let burst = env::var("HQL_RL_DB_BURST").as_deref().ok().map(|v| {
                    v.parse::<u32>()
                        .expect("Cannot parse HQL_RL_DB_BURST as u32")
                });
                Some(RateLimitConfig {
                    rps,
                    burst: burst.unwrap_or(rps),
                })
            } else {
                None
            }
        };

        let (nodes, markers) = Node::parse_from_env_with_markers("HQL_NODES");

        let mut slf = Self {
            node_id,
            nodes,
            markers,
            listen_addr_api,
            listen_addr_raft,
            data_dir: env::var("HQL_DATA_DIR")
                .unwrap_or_else(|_| "data".to_string())
                .into(),
            filename_db: env::var("HQL_FILENAME_DB")
                .unwrap_or_else(|_| "hiqlite.db".to_string())
                .into(),
            snapshot_in_place: env::var("HQL_SNAPSHOT_IN_PLACE")
                .as_deref()
                .unwrap_or("true")
                .parse()
                .expect("Cannot parse HQL_SNAPSHOT_IN_PLACE as bool"),
            log_statements: env::var("HQL_LOG_STATEMENTS")
                .as_deref()
                .unwrap_or("false")
                .parse()
                .expect("Cannot parse HQL_LOG_STATEMENTS as bool"),
            prepared_statement_cache_capacity: 1024,
            read_pool_size: env::var("HQL_READ_POOL_SIZE").map_or_else(
                |_| default_read_pool_size(),
                |v| v.parse().expect("Cannot parse HQL_READ_POOL_SIZE as usize"),
            ),
            saturated_pool_threshold: env::var("HQL_SATURATED_POOL_THRESHOLD").map_or(
                Duration::from_millis(100),
                |v| {
                    parse_duration(v)
                        .expect("Cannot parse HQL_SATURATED_POOL_THRESHOLD as Duration")
                },
            ),
            slow_query_threshold: env::var("HQL_SLOW_QUERY_THRESHOLD")
                .map_or(Duration::from_secs(1), |v| {
                    parse_duration(v).expect("Cannot parse HQL_SLOW_QUERY_THRESHOLD as Duration")
                }),
            log_slow_queries: env::var("HQL_LOG_SLOW_QUERIES")
                .as_deref()
                .unwrap_or("true")
                .parse()
                .expect("Cannot parse HQL_LOG_SLOW_QUERIES as bool"),
            wal_sync: if let Ok(v) = env::var("HQL_LOG_SYNC") {
                v.as_str()
                    .parse::<hiqlite_wal::LogSync>()
                    .expect("Cannot parse HQL_LOG_SYNC as LogSync")
            } else {
                hiqlite_wal::LogSync::IntervalMillis(200)
            },
            wal_size: env::var("HQL_WAL_SIZE")
                .ok()
                .as_deref()
                .map_or(8 * 1024 * 1024, |v| {
                    v.parse::<u32>().expect("Cannot parse HQL_WAL_SIZE as u32")
                }),
            #[cfg(feature = "cache")]
            cache_storage_disk,
            raft_config: Self::raft_config_with_heartbeat(logs_keep, heartbeat_interval),
            tls_raft: ServerTlsConfig::from_env("RAFT").expect("Error building Raft TLS config"),
            tls_api: ServerTlsConfig::from_env("API").expect("Error building API TLS config"),
            secret_raft: env::var("HQL_SECRET_RAFT").expect("HQL_SECRET_RAFT not found"),
            secret_api: env::var("HQL_SECRET_API").expect("HQL_SECRET_API not found"),
            secret_metrics: env::var("HQL_SECRET_METRICS").ok(),
            #[cfg(any(feature = "s3", feature = "dashboard"))]
            enc_keys: cryptr::EncKeys::from_env().expect("Cannot parse ENC_KEYS from ENV"),
            #[cfg(feature = "backup")]
            backup_config: backup::BackupConfig::from_env(),
            #[cfg(feature = "s3")]
            s3_config: crate::s3::S3Config::try_from_env(),
            #[cfg(feature = "dashboard")]
            password_dashboard: DashboardState::from_env().password_dashboard,
            #[cfg(feature = "dashboard")]
            insecure_cookie,
            health_check_delay: env::var("HQL_HEALTH_CHECK_DELAY")
                .ok()
                .as_deref()
                .map_or(Duration::from_secs(30), |v| {
                    parse_duration(v).expect("Cannot parse HQL_HEALTH_CHECK_DELAY as Duration")
                }),
            shutdown_delay: env::var("HQL_SHUTDOWN_DELAY")
                .ok()
                .as_deref()
                .map_or(DEFAULT_SHUTDOWN_DELAY, |v| {
                    parse_duration(v).expect("Cannot parse HQL_SHUTDOWN_DELAY as Duration")
                }),
            init_require_peers: env::var("HQL_INIT_REQUIRE_PEERS")
                .as_deref()
                .unwrap_or("false")
                .parse::<bool>()
                .expect("Cannot parse HQL_INIT_REQUIRE_PEERS as bool"),
            #[cfg(feature = "backup")]
            backup_keep_for_local,
            #[cfg(feature = "backup")]
            backup_file_prefix: env::var("HQL_BACKUP_FILE_PREFIX")
                .unwrap_or_else(|_| backup::DEFAULT_BACKUP_FILE_PREFIX.to_string())
                .into(),
            #[cfg(feature = "backup")]
            backup_restore_keep_previous: env::var("HQL_BACKUP_RESTORE_KEEP_PREVIOUS")
                .as_deref()
                .unwrap_or("false")
                .parse::<bool>()
                .expect("Cannot parse HQL_BACKUP_RESTORE_KEEP_PREVIOUS as bool"),
            #[cfg(feature = "cache")]
            rate_limit_cache,
            #[cfg(feature = "sqlite")]
            rate_limit_db,
        };

        slf.apply_election_disable();
        slf.is_valid()
            .expect("NodeConfig parsed from env is invalid");
        slf
    }

    /// Provides good defaults for a `RaftConfig` inside a fast network.
    #[must_use]
    pub fn default_raft_config(logs_until_snapshot: u64) -> RaftConfig {
        Self::raft_config_with_heartbeat(logs_until_snapshot, DEFAULT_HEARTBEAT_INTERVAL)
    }

    /// Builds the default `RaftConfig` with a custom heartbeat interval. Both Raft groups (DB and
    /// cache) share this config, so the value applies to each of them. The election timeouts
    /// derive from the heartbeat: the min is 2x the interval and the max 2x the min, which keeps
    /// openraft's required `heartbeat < min < max` ordering by construction.
    pub(crate) fn raft_config_with_heartbeat(
        logs_until_snapshot: u64,
        heartbeat_interval: Duration,
    ) -> RaftConfig {
        // openraft takes the timing values as u64 milliseconds
        let heartbeat_ms = heartbeat_interval.as_millis() as u64;
        let min_ms = heartbeat_ms * 2;
        RaftConfig {
            cluster_name: "hiqlite".to_string(),
            election_timeout_min: min_ms,
            election_timeout_max: min_ms * 2,
            heartbeat_interval: heartbeat_ms,
            install_snapshot_timeout: 100_000,
            max_payload_entries: 128,
            // openraft wants this above `logs_until_snapshot`: a snapshot built at the policy's own
            // window cannot fix a follower that lags by less than that window. Two windows is the
            // rule with margin, and it keeps the value tied to the snapshot policy by construction.
            replication_lag_threshold: logs_until_snapshot * 2,
            snapshot_policy: SnapshotPolicy::LogsSinceLast(logs_until_snapshot),
            snapshot_max_chunk_size: 4 * 1024 * 1024,
            // be careful when adjusting this because of `backup::restore_backup_cleanup_task()`
            max_in_snapshot_log_to_keep: 1,
            purge_batch_size: 1,
            enable_tick: true,
            enable_heartbeat: true,
            enable_elect: true,
            // Applies to both Raft groups. A wiped or corrupted volume must be able to re-sync on
            // its own. This flag only lets the leader reset its replication progress for a
            // follower whose log went backwards and replicate to it again from the leader's own
            // log. It never removes an entry and never lowers the commit index. Entries the
            // follower lost were lost by its storage: with `LogSync::Immediate` that takes a
            // wiped or damaged volume, with the async levels a power loss is enough (see
            // `NodeConfig::wal_sync`). Without this, a follower that reverts under the same leader
            // panics that leader in debug builds and stalls its replication in release builds,
            // which keeps the follower behind and protects nothing.
            // Set it to `Some(false)` on a node to keep the strict behavior.
            allow_log_reversion: Some(true),
            ..Default::default()
        }
    }

    #[cfg(any(feature = "s3", feature = "dashboard"))]
    pub(crate) fn init_enc_keys(&self) {
        let cloned = cryptr::EncKeys {
            enc_key_active: self.enc_keys.enc_key_active.clone(),
            enc_keys: self.enc_keys.enc_keys.clone(),
        };
        if cloned.init().is_err() {
            debug!("Cannot initialize ENC_KEYS - already initialized");
        }
    }

    /// Apply the `election_disable` marker of this node's own node line to the Raft config.
    ///
    /// `enable_elect = false` means the node never starts an election on its own, for both of its
    /// Raft groups. It still grants votes and it still accepts a leadership transfer, so it stays a
    /// fully voting member. A node that flips this at runtime with the `PUT /cluster/election`
    /// endpoint reverts to this config value when it restarts.
    ///
    /// A `learner_only` node needs nothing here: openraft never lets a Learner campaign.
    ///
    /// The config parsers from env and TOML apply this on their own. Call it after you set
    /// `markers` on a config you built by hand.
    pub fn apply_election_disable(&mut self) {
        if self.markers.get(self.node_id) != Some(NodeMarker::ElectionDisable) {
            return;
        }
        self.raft_config.enable_elect = false;
        warn!(
            "Node {} has 'election_disable' set: it will never start an election on its own \
             (both Raft groups). A restart reverts any runtime change back to this value.",
            self.node_id
        );
    }

    /// Validates the config
    ///
    /// # Errors
    ///
    /// [`Error::Config`] for an empty node list, a `node_id` below 1 or carried by no node
    /// line, duplicate node ids, a `read_pool_size` outside `1..=MAX_READ_POOL_SIZE`, a zero
    /// `heartbeat_interval`, a `backup_file_prefix` that is not a plain file name prefix, secrets
    /// shorter than 16 characters, an empty encryption key set, an `enc_key_active` that points
    /// to no key, and a dashboard password shorter than 16 characters.
    pub fn is_valid(&self) -> Result<(), Error> {
        if self.nodes.is_empty() {
            return Err(Error::Config("'nodes' must not be empty".into()));
        }

        if self.node_id < 1 {
            return Err(Error::Config("'node_id' must be >= 1".into()));
        }

        if !self.nodes.iter().any(|node| node.id == self.node_id) {
            return Err(Error::Config(
                format!("'node_id' {} not found in 'nodes'", self.node_id).into(),
            ));
        }

        let mut ids = BTreeSet::new();
        for node in &self.nodes {
            ids.insert(node.id);
        }
        if ids.len() != self.nodes.len() {
            return Err(Error::Config(
                format!(
                    "Invalid nodes configured: must not contain duplicate IDs: {:?}",
                    self.nodes
                )
                .into(),
            ));
        }

        if self.nodes.len() > 1 && self.shutdown_delay < MIN_CLUSTER_SHUTDOWN_DELAY {
            return Err(Error::Config(
                format!(
                    "'shutdown_delay' must be at least {MIN:?} for a cluster, so load balancers \
                     stop routing to a node before it shuts down - found {found:?}",
                    MIN = MIN_CLUSTER_SHUTDOWN_DELAY,
                    found = self.shutdown_delay,
                )
                .into(),
            ));
        }

        if self.saturated_pool_threshold.is_zero() {
            return Err(Error::Config(
                "'saturated_pool_threshold' must be larger than zero".into(),
            ));
        }

        if self.slow_query_threshold.is_zero() {
            return Err(Error::Config(
                "'slow_query_threshold' must be larger than zero".into(),
            ));
        }

        // openraft rejects a zero heartbeat too, but only after its election timeout check,
        // which would report the derived timeouts instead of the actual broken value.
        if self.raft_config.heartbeat_interval == 0 {
            return Err(Error::Config(
                "'heartbeat_interval' must be larger than zero".into(),
            ));
        }

        if !(1..=MAX_READ_POOL_SIZE).contains(&self.read_pool_size) {
            return Err(Error::Config(
                format!("'read_pool_size' must be in 1..={MAX_READ_POOL_SIZE}").into(),
            ));
        }

        #[cfg(feature = "backup")]
        if !backup::is_valid_file_prefix(&self.backup_file_prefix) {
            return Err(Error::Config(
                "'backup_file_prefix' must be a plain file name prefix: non-empty and only letters, \
                 digits, '.', '-' and '_'"
                    .into(),
            ));
        }

        if self.secret_raft.len() < 16 || self.secret_api.len() < 16 {
            return Err(Error::Config(
                "'secret_raft' and 'secret_api' should be at least 16 characters long".into(),
            ));
        }

        if let Some(secret_metrics) = &self.secret_metrics {
            if secret_metrics.len() < 16 {
                return Err(Error::Config(
                    "'secret_metrics' should be at least 16 characters long".into(),
                ));
            }
            // the whole point of a separate secret is that a scrape config never holds one that
            // can modify the cluster
            if secret_metrics == &self.secret_api {
                return Err(Error::Config(
                    "'secret_metrics' must be different from 'secret_api'".into(),
                ));
            }
        }

        #[cfg(any(feature = "dashboard", feature = "s3"))]
        {
            if self.enc_keys.enc_keys.is_empty() {
                return Err(Error::Config(
                    "'enc_keys.enc_keys' must not be empty".into(),
                ));
            }
            let active_valid = self
                .enc_keys
                .enc_keys
                .iter()
                .any(|(id, _)| id == &self.enc_keys.enc_key_active);
            if !active_valid {
                return Err(Error::Config(
                    "Invalid 'enc_keys.enc_key_active', does not point to an existing key".into(),
                ));
            }
        }

        #[cfg(feature = "dashboard")]
        if let Some(pwd) = &self.password_dashboard
            && pwd.len() < 16
        {
            return Err(Error::Config(
                "password_dashboard should be at least 14 characters long".into(),
            ));
        }

        self.raft_config
            .clone()
            .validate()
            .map_err(|err| Error::Config(format!("'raft_config' is invalid: {err}").into()))?;

        if self.log_statements {
            warn!(
                r"

!!! CAUTION !!!
Statement logging is activated - this can leak sensitive information into your logs,
as it will log query parameters as well. Be careful when using this in production and
clean up logs after debugging!
"
            );
        }

        Ok(())
    }

    pub(crate) fn node_id_from_hostname() -> NodeId {
        let binding = hostname::get().expect("Cannot read hostname");
        let hostname = binding.to_str().expect("Invalid hostname format");
        match hostname.rsplit_once('-') {
            None => {
                panic!("Cannot split off the NODE_ID from the hostname {hostname}");
            }
            Some((_, id)) => {
                let id_hostname = id.parse::<u64>().expect("Cannot parse HQL_NODE_ID to u64");
                // the hostnames for k8s sts always start at 0, but we need to start at 1
                id_hostname + 1
            }
        }
    }
}

impl From<&str> for Node {
    fn from(s: &str) -> Self {
        Self::parse_line(s).0
    }
}

impl Node {
    /// Parse a single node line out of `nodes` / `HQL_NODES`.
    ///
    /// The format is `id addr_raft addr_api`, plus the optional marker tokens `election_disable`
    /// and `learner_only`. The second return value holds the markers that line names, and
    /// [`Node::parse_lines`] resolves a line naming both. Anything else is a config error and
    /// panics loudly.
    ///
    /// # Panics
    ///
    /// If the line is not `id addr_raft addr_api` followed by markers, if it names an unknown
    /// marker, if it names more than two of them, or if the id does not parse as a `u64`.
    #[must_use]
    pub fn parse_line(s: &str) -> (Self, Vec<NodeMarker>) {
        let mut tokens = s.split_whitespace();
        let (id, addr_raft, addr_api) = (tokens.next(), tokens.next(), tokens.next());

        let Some((id, addr_raft, addr_api)) =
            id.zip(addr_raft).zip(addr_api).map(|((i, r), a)| (i, r, a))
        else {
            panic!("invalid format for HQL_NODES, expected 'id addr_raft addr_api': {s}");
        };

        // The shape is checked before the tokens are named, so a line with too many values is
        // reported as that, whatever the extra token contains.
        let tokens = tokens.collect::<Vec<&str>>();
        if tokens.len() > 2 {
            panic!("invalid format for HQL_NODES, too many values: {s}");
        }
        let markers = tokens
            .into_iter()
            .map(|token| {
                NodeMarker::from_token(token).unwrap_or_else(|| {
                    panic!("invalid format for HQL_NODES, unknown node marker '{token}': {s}")
                })
            })
            .collect::<Vec<_>>();

        let id = id
            .parse::<u64>()
            .expect("Cannot parse Node ID from HQL_NODES to u64");

        (
            Self {
                id,
                addr_raft: addr_raft.to_string(),
                addr_api: addr_api.to_string(),
            },
            markers,
        )
    }

    /// Parse a full node list, given as one line per node, and resolve its markers to the node ids
    /// carrying them. See [`Node::parse_line`].
    ///
    /// `election_disable` is collected first and `learner_only` last, so a node line naming both
    /// ends up `learner_only`: that is the more restrictive marker, and a Learner can never lead
    /// anyway.
    pub fn parse_lines<S: AsRef<str>>(
        lines: impl IntoIterator<Item = S>,
    ) -> (Vec<Self>, NodeMarkers) {
        let parsed = lines
            .into_iter()
            .filter(|line| !line.as_ref().trim().is_empty())
            .map(|line| Self::parse_line(line.as_ref()))
            .collect::<Vec<_>>();

        let mut markers = NodeMarkers::default();
        for marker in [NodeMarker::ElectionDisable, NodeMarker::LearnerOnly] {
            for (node, found) in &parsed {
                if found.contains(&marker) {
                    markers.insert(node.id, marker);
                }
            }
        }

        let mut nodes = Vec::with_capacity(parsed.len());
        for (node, _) in parsed {
            nodes.push(node);
        }

        (nodes, markers)
    }

    #[must_use]
    pub fn parse_from_env(env_var: &str) -> Vec<Self> {
        Self::parse_from_env_with_markers(env_var).0
    }

    /// Parse the node list from the given env var, where every node is one line, and resolve its
    /// markers to the node ids carrying them. See [`Node::parse_line`] and [`Node::parse_lines`].
    ///
    /// # Panics
    ///
    /// If the given env var does not exist, and everything [`Node::parse_line`] panics on for a
    /// broken node line.
    #[must_use]
    pub fn parse_from_env_with_markers(env_var: &str) -> (Vec<Self>, NodeMarkers) {
        let value = env::var(env_var).unwrap_or_else(|_| panic!("{env_var} does not exist"));
        Self::parse_lines(value.lines())
    }
}

#[cfg(test)]
mod tests {
    use crate::{MAX_READ_POOL_SIZE, Node, NodeConfig, NodeMarker, NodeMarkers};
    use std::time::Duration;

    #[test]
    fn test_config_from_env() {
        let c = NodeConfig::from_env_file("hiqlite.env");
        println!("{c:?}");

        assert_eq!(c.node_id, 1);
        assert_eq!(
            c.nodes,
            vec![Node {
                id: 1,
                addr_raft: "localhost:8100".to_string(),
                addr_api: "localhost:8200".to_string(),
            },]
        );
        assert_eq!(c.data_dir, "data");
        assert_eq!(c.filename_db, "hiqlite.db");
        assert!(c.log_statements);

        assert_eq!(c.secret_raft, "SuperSecureSecret1337");
        assert_eq!(c.secret_api, "SuperSecureSecret1337");
        assert!(c.markers.is_empty());
        assert!(!c.init_require_peers);
        assert!(c.raft_config.enable_elect);
    }

    #[test]
    fn node_line_parses_plain_and_marked() {
        let (node, markers) = Node::parse_line("1 localhost:8100 localhost:8200");
        assert_eq!(node.id, 1);
        assert_eq!(node.addr_raft, "localhost:8100");
        assert_eq!(node.addr_api, "localhost:8200");
        assert!(markers.is_empty());

        let (node, markers) =
            Node::parse_line("3 198.51.100.9:8100 198.51.100.9:8200 learner_only");
        assert_eq!(node.id, 3);
        assert_eq!(node.addr_api, "198.51.100.9:8200");
        assert_eq!(markers, vec![NodeMarker::LearnerOnly]);

        let (node, markers) =
            Node::parse_line("3 198.51.100.9:8100 198.51.100.9:8200 election_disable");
        assert_eq!(node.id, 3);
        assert_eq!(markers, vec![NodeMarker::ElectionDisable]);
    }

    #[test]
    fn node_lines_resolve_their_markers() {
        let (nodes, markers) = Node::parse_lines([
            "1 10.0.0.1:8100 10.0.0.1:8200",
            "2 10.0.0.2:8100 10.0.0.2:8200 election_disable",
            "3 198.51.100.9:8100 198.51.100.9:8200 learner_only",
            "4 198.51.100.10:8100 198.51.100.10:8200 election_disable learner_only",
        ]);

        assert_eq!(nodes.len(), 4);
        assert_eq!(
            markers,
            marker_map(&[
                (2, NodeMarker::ElectionDisable),
                (3, NodeMarker::LearnerOnly),
                (4, NodeMarker::LearnerOnly),
            ])
        );
    }

    #[test]
    #[should_panic(expected = "unknown node marker 'nope'")]
    fn node_line_rejects_an_unknown_marker() {
        // The panic is the whole point, so the assert below never runs; it is here to keep the
        // refused line's value used and named.
        let (node, markers) = Node::parse_line("1 10.0.0.1:8100 10.0.0.1:8200 nope");
        assert!(
            markers.is_empty(),
            "the line must be refused, it parsed to {node:?}"
        );
    }

    #[test]
    #[should_panic(expected = "too many values")]
    fn node_line_rejects_extra_values() {
        let (node, markers) =
            Node::parse_line("1 10.0.0.1:8100 10.0.0.1:8200 election_disable learner_only extra");
        assert!(
            markers.is_empty(),
            "the line must be refused, it parsed to {node:?}"
        );
    }

    #[test]
    #[should_panic(expected = "expected 'id addr_raft addr_api'")]
    fn node_line_rejects_missing_values() {
        let (node, markers) = Node::parse_line("1 10.0.0.1:8100");
        assert!(
            markers.is_empty(),
            "the line must be refused, it parsed to {node:?}"
        );
    }

    #[test]
    fn a_marked_node_disables_its_own_election() {
        let mut config = NodeConfig {
            node_id: 3,
            nodes: vec![node(1), node(2), node(3)],
            markers: marker_map(&[(3, NodeMarker::ElectionDisable)]),
            ..Default::default()
        };

        assert!(config.raft_config.enable_elect);
        config.apply_election_disable();
        assert!(!config.raft_config.enable_elect);
    }

    #[test]
    fn an_unmarked_node_keeps_its_election_enabled() {
        let mut config = NodeConfig {
            node_id: 1,
            nodes: vec![node(1), node(2), node(3)],
            markers: marker_map(&[(3, NodeMarker::ElectionDisable)]),
            ..Default::default()
        };

        config.apply_election_disable();
        assert!(config.raft_config.enable_elect);
    }

    #[test]
    fn a_learner_only_node_keeps_its_election_enabled() {
        // openraft never lets a Learner campaign, so the `learner_only` marker must not touch
        // `enable_elect` - a promoted learner needs its elections back without a restart.
        let mut config = NodeConfig {
            node_id: 3,
            nodes: vec![node(1), node(2), node(3)],
            markers: marker_map(&[(3, NodeMarker::LearnerOnly)]),
            ..Default::default()
        };

        config.apply_election_disable();
        assert!(config.raft_config.enable_elect);
    }

    #[test]
    fn config_checks_the_metrics_secret() {
        let config = |secret_metrics: Option<&str>| NodeConfig {
            node_id: 1,
            nodes: vec![node(1)],
            secret_raft: "0123456789abcdef".into(),
            secret_api: "0123456789abcdef".into(),
            secret_metrics: secret_metrics.map(String::from),
            ..Default::default()
        };

        // other feature-dependent checks (e.g. `enc_keys`) may still fail, but never this one
        let about_metrics = |c: NodeConfig| {
            c.is_valid()
                .err()
                .is_some_and(|err| err.to_string().contains("secret_metrics"))
        };
        assert!(!about_metrics(config(None)));
        assert!(!about_metrics(config(Some("fedcba9876543210"))));

        let err = config(Some("short")).is_valid().unwrap_err().to_string();
        assert!(err.contains("secret_metrics"), "{err}");
        let err = config(Some("0123456789abcdef"))
            .is_valid()
            .unwrap_err()
            .to_string();
        assert!(err.contains("different from 'secret_api'"), "{err}");
    }

    #[test]
    fn config_rejects_a_read_pool_size_outside_its_range() {
        for size in [0, MAX_READ_POOL_SIZE + 1] {
            let config = NodeConfig {
                node_id: 1,
                nodes: vec![node(1)],
                secret_raft: "0123456789abcdef".into(),
                secret_api: "0123456789abcdef".into(),
                read_pool_size: size,
                ..Default::default()
            };

            let err = config.is_valid().unwrap_err().to_string();
            assert!(err.contains("read_pool_size"), "{size}: {err}");
        }
    }

    #[test]
    fn config_rejects_a_short_shutdown_delay_for_a_cluster_only() {
        let config = |nodes: Vec<Node>, delay: Duration| NodeConfig {
            node_id: 1,
            nodes,
            secret_raft: "0123456789abcdef".into(),
            secret_api: "0123456789abcdef".into(),
            shutdown_delay: delay,
            ..Default::default()
        };

        for delay in [Duration::ZERO, Duration::from_millis(2999)] {
            let err = config(vec![node(1), node(2), node(3)], delay)
                .is_valid()
                .unwrap_err()
                .to_string();
            assert!(err.contains("shutdown_delay"), "{delay:?}: {err}");
        }
        // other checks may fail on this minimal config with some features, so only the delay
        // check is looked at
        let delay_ok = |c: NodeConfig| {
            c.is_valid()
                .err()
                .is_none_or(|err| !err.to_string().contains("shutdown_delay"))
        };
        assert!(delay_ok(config(
            vec![node(1), node(2), node(3)],
            Duration::from_secs(3)
        )));
        // a single instance skips the delay, so any value is fine there
        assert!(delay_ok(config(vec![node(1)], Duration::ZERO)));
    }

    #[test]
    fn config_rejects_nodes_that_share_a_node_id() {
        let config = NodeConfig {
            node_id: 1,
            nodes: vec![node(1), node(1), node(2)],
            secret_raft: "0123456789abcdef".into(),
            secret_api: "0123456789abcdef".into(),
            ..Default::default()
        };

        let err = config.is_valid().unwrap_err().to_string();
        assert!(err.contains("duplicate IDs"), "{err}");
    }

    #[test]
    fn default_raft_config_derives_election_timeouts_from_the_heartbeat() {
        let config = NodeConfig::default_raft_config(100_000);
        assert_eq!(config.heartbeat_interval, 200);
        assert_eq!(config.election_timeout_min, 400);
        assert_eq!(config.election_timeout_max, 800);
        // the derived values must satisfy openraft's own validation
        config
            .clone()
            .validate()
            .expect("derived election timeouts must be valid");
    }

    #[test]
    fn raft_config_with_heartbeat_derives_min_2x_and_max_2x_the_min() {
        let config = NodeConfig::raft_config_with_heartbeat(100_000, Duration::from_millis(150));
        assert_eq!(config.heartbeat_interval, 150);
        assert_eq!(config.election_timeout_min, 300);
        assert_eq!(config.election_timeout_max, 600);
        config
            .clone()
            .validate()
            .expect("derived election timeouts must be valid");
    }

    #[test]
    fn config_rejects_a_zero_heartbeat_interval() {
        let mut config = NodeConfig {
            node_id: 1,
            nodes: vec![node(1)],
            secret_raft: "0123456789abcdef".into(),
            secret_api: "0123456789abcdef".into(),
            ..Default::default()
        };
        config.raft_config.heartbeat_interval = 0;

        let err = config.is_valid().unwrap_err().to_string();
        assert!(err.contains("heartbeat_interval"), "{err}");
    }

    fn marker_map(markers: &[(u64, NodeMarker)]) -> NodeMarkers {
        markers.iter().copied().collect()
    }

    fn node(id: u64) -> Node {
        Node {
            id,
            addr_raft: format!("10.0.0.{id}:8100"),
            addr_api: format!("10.0.0.{id}:8200"),
        }
    }
}
