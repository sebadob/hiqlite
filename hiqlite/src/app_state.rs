#[cfg(any(feature = "cache", feature = "sqlite"))]
use crate::network::raft_server::SnapshotReceiver;
use crate::{NodeId, NodeMarker, NodeMarkers};
use jiff::Timestamp;
use serde::Deserialize;
use std::fmt::Debug;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::Mutex;

#[cfg(any(feature = "backup", feature = "dashboard"))]
use crate::client::stream::ClientStreamReq;
#[cfg(feature = "dashboard")]
use crate::dashboard::DashboardState;
#[cfg(feature = "sqlite")]
use crate::reader::ReadPool;
#[cfg(feature = "s3")]
use crate::s3::S3Config;
#[cfg(feature = "dlock")]
use crate::store::state_machine::memory::dlock_handler::LockRequest;
#[cfg(feature = "listen_notify")]
use crate::store::state_machine::memory::notify_handler::NotifyRequest;
#[cfg(feature = "cache")]
use crate::store::state_machine::memory::{
    TypeConfigCache,
    state_machine::{Caches, StateMachineMemory},
};
#[cfg(feature = "sqlite")]
use crate::store::state_machine::sqlite::{
    TypeConfigSqlite, state_machine::StateMachineSqlite, writer::WriterRequest,
};
#[cfg(any(feature = "backup", feature = "dashboard"))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RaftType {
    #[cfg(feature = "sqlite")]
    Sqlite,
    #[cfg(feature = "cache")]
    Cache,
    Unknown,
}

impl RaftType {
    pub fn as_str(&self) -> &str {
        match self {
            #[cfg(feature = "sqlite")]
            RaftType::Sqlite => "sqlite",
            #[cfg(feature = "cache")]
            RaftType::Cache => "cache",
            RaftType::Unknown => "unknown",
        }
    }
}

// Representation of an application state. This struct can be shared around to share
// instances of raft, store and more.
pub(crate) struct AppState {
    pub app_start: Timestamp,
    pub is_shutting_down: AtomicBool,
    pub servers_closed: flume::Receiver<()>,
    #[cfg(feature = "backup")]
    pub backups_dir: String,
    /// The prefix of every backup file name - see `NodeConfig`'s `backup_file_prefix`.
    #[cfg(feature = "backup")]
    pub backup_file_prefix: String,
    pub id: NodeId,
    #[cfg(feature = "cache")]
    pub nodes: Vec<crate::Node>,
    pub addr_api: String,
    #[cfg(feature = "sqlite")]
    pub raft_db: StateRaftDB,
    #[cfg(feature = "cache")]
    pub raft_cache: StateRaftCache,
    /// True while this node leads the sqlite group.
    ///
    /// openraft's `on_leader_change` callbacks of `raft_db` maintain it: `start` on a committed
    /// vote for this node, `stop` when the leader id moves away from it. That is the same
    /// condition `RaftMetrics::current_leader == Some(id)` reports, because openraft names a
    /// leader only for a committed vote. Flags built this way read only the newest vote, so a
    /// burst of leadership changes that the watch task collapses into one notification leaves
    /// them correct.
    ///
    /// A routing hint, never an authority: the Raft layer checks leadership again on every write
    /// it accepts, and a stale `true` is answered with a leader redirect.
    #[cfg(feature = "sqlite")]
    pub is_leader_db: Arc<AtomicBool>,
    /// True while this node leads the cache group. See `is_leader_db`.
    #[cfg(feature = "cache")]
    pub is_leader_cache: Arc<AtomicBool>,
    /// openraft keeps its leader watch task alive only while these handles live, so they are
    /// stored next to the flags they feed and dropped with the state. A dropped handle stops the
    /// updates silently: the flag keeps its last value.
    #[cfg(feature = "sqlite")]
    #[expect(
        dead_code,
        reason = "a keep-alive of openraft's watch task, read by nothing on purpose"
    )]
    pub(crate) leader_watch_db: openraft::raft::WatchChangeHandle<TypeConfigSqlite>,
    /// See `leader_watch_db`.
    #[cfg(feature = "cache")]
    #[expect(
        dead_code,
        reason = "a keep-alive of openraft's watch task, read by nothing on purpose"
    )]
    pub(crate) leader_watch_cache: openraft::raft::WatchChangeHandle<TypeConfigCache>,
    pub raft_lock: Arc<Mutex<()>>,
    #[cfg(feature = "s3")]
    pub s3_config: Option<Arc<S3Config>>,
    pub secret_raft: String,
    pub secret_api: String,
    pub secret_metrics: Option<String>,
    #[cfg(feature = "dashboard")]
    pub dashboard: DashboardState,
    #[cfg(any(feature = "backup", feature = "dashboard"))]
    pub client_request_id: AtomicUsize,
    #[cfg(any(feature = "backup", feature = "dashboard"))]
    pub tx_client_stream: flume::Sender<ClientStreamReq>,
    pub health_check_delay: Duration,
    /// See `NodeConfig::shutdown_delay`.
    pub shutdown_delay: Duration,
    /// The node line markers of the whole cluster list, keyed by node id. See `NodeConfig::markers`.
    pub markers: NodeMarkers,
}

impl AppState {
    /// This node's own node line marker, `None` when its line carries none.
    pub(crate) fn marker(&self) -> Option<NodeMarker> {
        self.markers.get(self.id)
    }

    /// True when this node's own id is marked `learner_only`: it joins as a learner and stays one.
    pub(crate) fn is_learner_only(&self) -> bool {
        self.marker() == Some(NodeMarker::LearnerOnly)
    }
}

impl AppState {
    /// The "this node leads this group" flag of [`Self::watch_leader`], seeded from the metrics.
    ///
    /// openraft's callbacks fire on a change only, never for the state a node starts in, so a
    /// node that is already the leader here needs its flag set before the first callback.
    pub(crate) async fn leader_flag<C, SM>(
        raft: &openraft::Raft<C, SM>,
        node_id: NodeId,
    ) -> Arc<AtomicBool>
    where
        C: openraft::RaftTypeConfig<NodeId = NodeId>,
        SM: openraft::storage::RaftStateMachine<C>,
    {
        Arc::new(AtomicBool::new(
            raft.current_leader().await == Some(node_id),
        ))
    }

    /// Keep an atomic flag set while this node leads one Raft group, fed by openraft's
    /// `on_leader_change` callbacks.
    ///
    /// openraft calls `start` on a committed vote naming this node and `stop` when the leader id
    /// moves away from it - the same condition `RaftMetrics::current_leader == Some(id)` reports,
    /// because it names a leader only for a committed vote. The callbacks read the newest vote
    /// only, so leadership changes that the watch task collapses into one notification cannot
    /// leave the flag behind: it is a function of the current vote, not of the path it took.
    ///
    /// The returned handle keeps openraft's watch task alive and must be stored for as long as
    /// the flag has to stay current - openraft ends the task when the handle drops, and the flag
    /// then quietly keeps its last value. The callbacks only ever store: openraft awaits each
    /// callback before it delivers the next vote change, and it does the "is this me" comparison
    /// itself, so the callbacks never look at the node id.
    pub(crate) fn watch_leader<C, SM>(
        raft: &openraft::Raft<C, SM>,
        flag: &Arc<AtomicBool>,
    ) -> openraft::raft::WatchChangeHandle<C>
    where
        C: openraft::RaftTypeConfig<NodeId = NodeId>,
        SM: openraft::storage::RaftStateMachine<C>,
    {
        let start = {
            let flag = flag.clone();
            move |_leader_id: C::LeaderId| {
                let flag = flag.clone();
                async move { flag.store(true, std::sync::atomic::Ordering::Release) }
            }
        };
        let stop = {
            let flag = flag.clone();
            move |_leader_id: C::LeaderId| {
                let flag = flag.clone();
                async move { flag.store(false, std::sync::atomic::Ordering::Release) }
            }
        };
        raft.on_leader_change(start, stop)
    }
}

#[cfg(any(feature = "backup", feature = "dashboard"))]
impl AppState {
    #[inline]
    pub fn new_request_id(&self) -> usize {
        self.client_request_id.fetch_add(1, Ordering::Relaxed)
    }
}

#[cfg(feature = "sqlite")]
pub struct StateRaftDB {
    pub raft: openraft::Raft<TypeConfigSqlite, StateMachineSqlite>,
    pub shutdown_handle: hiqlite_wal::ShutdownHandle,
    pub sql_writer: flume::Sender<WriterRequest>,
    pub(crate) read_actors: Arc<ReadPool>,
    /// Where the network layer assembles an incoming snapshot, for the state machine to read.
    pub path_snapshots: String,
    /// Which connection may write that receive file, held for as long as an install reads it.
    pub(crate) snapshot_receiver: SnapshotReceiver,
    pub log_statements: bool,
    pub is_raft_stopped: Arc<AtomicBool>,
    pub is_startup_finished: Arc<AtomicBool>,
    /// The last log index this node has to re-apply before it is ready, taken from its own log
    /// store at startup. A single node targets its whole log tail, a cluster node the persisted
    /// `committed` pointer. `None` when the log store has no pointer to give, which is the case
    /// for a pristine node and for the in-memory cache store.
    pub startup_replay_target: Option<u64>,
    /// Set once the startup replay has finished, so it is never checked again afterward.
    pub startup_replay_done: AtomicBool,
    /// This node's backup outcomes since it started, for `GET /backup`.
    #[cfg(feature = "backup")]
    pub backup_status: Arc<crate::backup::BackupStatus>,
}

#[cfg(feature = "cache")]
pub struct StateRaftCache {
    pub raft: openraft::Raft<TypeConfigCache, Arc<StateMachineMemory>>,
    pub tx_caches: Caches,
    #[cfg(feature = "listen_notify")]
    pub tx_notify: flume::Sender<NotifyRequest>,
    #[cfg(feature = "listen_notify")]
    pub rx_notify: flume::Receiver<(i64, Vec<u8>)>,
    #[cfg(feature = "dlock")]
    pub tx_dlock: flume::Sender<LockRequest>,
    pub is_raft_stopped: Arc<AtomicBool>,
    pub is_startup_finished: Arc<AtomicBool>,
    pub shutdown_handle: Option<hiqlite_wal::ShutdownHandle>,
    /// Where the network layer assembles an incoming snapshot, for the state machine to read.
    pub path_snapshots: String,
    /// Which connection may write that receive file, held for as long as an install reads it.
    pub(crate) snapshot_receiver: SnapshotReceiver,
    /// The last log index this node has to re-apply before it is ready, taken from its own log
    /// store at startup. A single node targets its whole log tail, a cluster node the persisted
    /// `committed` pointer. `None` when the log store has no pointer to give, which is the case
    /// for a pristine node and for the in-memory cache store.
    pub startup_replay_target: Option<u64>,
    /// Set once the startup replay has finished, so it is never checked again afterward.
    pub startup_replay_done: AtomicBool,
    #[cfg(feature = "cache")]
    pub cache_storage_disk: bool,
}

#[cfg(feature = "sqlite")]
impl StateRaftDB {
    /// See [`check_startup_replay`].
    pub(crate) fn check_replay(&self) -> Result<(), crate::Error> {
        if self
            .startup_replay_done
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(());
        }
        let last_applied = self.raft.watch_apply_progress().get().map(|id| id.index);
        check_startup_replay(self.startup_replay_target, last_applied, "sqlite")?;
        self.startup_replay_done
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Writes a few logs, builds a snapshot and purges the logs it covers, so that the log never
    /// starts at ID 1 again afterward. Then a node that joins later always receives the snapshot
    /// instead of replaying the log from ID 1, and the WAL log ID can roll over.
    ///
    /// It returns once the purge is done. This node must be the leader, otherwise the logs are not
    /// written and this waits forever, and so it does while the leader has no quorum. The purge
    /// is retried until it succeeds, because the log must not keep its first ID.
    pub(crate) async fn snapshot_purge_logs(&self) -> Result<(), crate::Error> {
        use crate::store::state_machine::sqlite::state_machine::QueryWrite;
        use openraft::type_config::async_runtime::watch::WatchReceiver;
        use tokio::time::{self, Instant};
        use tracing::{debug, error, info};

        let last_applied = || {
            self.raft
                .metrics()
                .borrow_watched()
                .last_applied
                .map_or(0, |id| id.index)
        };

        let reqs = 10;
        let target = last_applied() + reqs;
        for _ in 0..reqs {
            let start = Instant::now();
            match self.raft.client_write(QueryWrite::RTT).await {
                Ok(_) => {
                    info!("Raft RTT: {} micros", start.elapsed().as_micros());
                }
                Err(err) => {
                    error!("Raft RTT request error: {}", err);
                }
            }
        }

        let last_log;
        loop {
            let index = last_applied();
            if index >= target {
                debug!("Found high enough last_applied log id");
                last_log = index;
                break;
            }
            time::sleep(Duration::from_millis(50)).await;
        }

        debug!("Taking snapshot now");
        self.raft.trigger().snapshot().await?;

        // wait until the snapshot covers `last_log`
        while self
            .raft
            .metrics()
            .borrow_watched()
            .snapshot
            .is_none_or(|id| id.index < last_log)
        {
            info!("Waiting for snapshot build to finish");
            time::sleep(Duration::from_millis(100)).await;
        }

        debug!("Purging logs");
        while let Err(err) = self.raft.trigger().purge_log(last_log).await {
            // It's very important to retry until success. If we had an upper limit and exit early,
            // the only thing we could do is actually panic. This is important because the first
            // WAL logs entry MUST NOT start fresh. Otherwise, it would screw up the backup logic.
            // -> retry until success, which will usually succeed instantly
            error!("Error during logs purge: {}", err);
            time::sleep(Duration::from_millis(100)).await;
        }

        // openraft only schedules the purge, e.g. a leader waits for a running replication
        while self
            .raft
            .metrics()
            .borrow_watched()
            .purged
            .is_none_or(|id| id.index < last_log)
        {
            debug!("Waiting for the logs purge to finish");
            time::sleep(Duration::from_millis(100)).await;
        }

        Ok(())
    }
}

#[cfg(feature = "cache")]
impl StateRaftCache {
    /// See [`check_startup_replay`].
    pub(crate) fn check_replay(&self) -> Result<(), crate::Error> {
        if self
            .startup_replay_done
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(());
        }
        let last_applied = self.raft.watch_apply_progress().get().map(|id| id.index);
        check_startup_replay(self.startup_replay_target, last_applied, "cache")?;
        self.startup_replay_done
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// Returns an error while the node is still re-applying the log it found at startup.
///
/// After a restart the state machine is behind the node's own log, and after an unclean stop it
/// may even be empty. Reporting ready in that window lets an application read stale or missing
/// data. The target comes from the local log store only, so the check never needs a peer: a
/// single node takes its log tail, because it commits on its own, and a cluster node takes the
/// persisted `committed` pointer, which is the part of its log that is guaranteed to replay.
/// Entries committed after that pointer are not this gate's job - the leader sends them once the
/// node joins, and `wait_for_cluster_sync` waits for them. The target is fixed at startup, so
/// writes accepted afterward never move it, and once it is reached the check is latched.
#[cfg(any(feature = "sqlite", feature = "cache"))]
fn check_startup_replay(
    target: Option<u64>,
    last_applied: Option<u64>,
    raft_name: &str,
) -> Result<(), crate::Error> {
    if let Some(target) = target
        && last_applied.is_none_or(|applied| applied < target)
    {
        return Err(crate::Error::Error(
            format!(
                "{raft_name}: still re-applying its log after startup (applied {last_applied:?} \
                 of {target})"
            )
            .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(target: Option<u64>, last_applied: Option<u64>) -> bool {
        check_startup_replay(target, last_applied, "test").is_ok()
    }

    /// The gate must stay open when the log store has no pointer to give - a pristine node and
    /// the in-memory cache store - and it must close on every shape of "not replayed yet",
    /// including a state machine that was wiped and has applied nothing at all.
    #[test]
    fn startup_replay_gate() {
        // no target: nothing to wait for, the node is ready
        assert!(ready(None, None));
        assert!(ready(None, Some(7)));

        // a cluster node whose state machine was wiped has applied nothing, and its target is the
        // persisted `committed` pointer - this is the case a cluster never gated on before
        assert!(!ready(Some(100), None));

        // mid-replay
        assert!(!ready(Some(100), Some(0)));
        assert!(!ready(Some(100), Some(99)));

        // the target is reached
        assert!(ready(Some(100), Some(100)));

        // the leader already sent more than the startup target: the gate is behind the state
        // machine, not in front of it
        assert!(ready(Some(100), Some(140)));
    }
}
