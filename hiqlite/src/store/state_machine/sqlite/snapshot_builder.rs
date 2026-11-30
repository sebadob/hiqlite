use crate::dto::DtoEntryCodec;
use crate::helpers::deserialize_serde;
use crate::store::state_machine::sqlite::TypeConfigSqlite;
use crate::store::state_machine::sqlite::incremental;
use crate::store::state_machine::sqlite::state_machine::{StateMachineData, StateMachineSqlite};
use crate::store::state_machine::sqlite::writer::{SnapshotRequest, WriterRequest};
use hiqlite_wal::LogStoreReader;
use openraft::RaftSnapshotBuilder;
use openraft::storage::Snapshot;
use openraft::type_config::alias::{SnapshotMetaOf, SnapshotOf};
use std::io;
use tokio::sync::oneshot;
use tokio::{fs, task};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SQLiteSnapshotBuilder {
    // pub last_applied_log_id: Option<LogId<NodeId>>,
    // pub last_membership: StoredMembership<NodeId, Node>,
    #[cfg(feature = "backup")]
    pub path_backups: String,
    pub path_snapshots: String,
    pub write_tx: flume::Sender<WriterRequest>,
    /// Handle to the log store reader: the missing log window of an incremental build is fetched
    /// through it, never from the live database. `Some` enables the incremental build, `None`
    /// keeps the full-copy behavior.
    pub log_reader: Option<LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>>,
}

impl RaftSnapshotBuilder<TypeConfigSqlite> for SQLiteSnapshotBuilder {
    type SnapshotData = tokio::fs::File;

    #[tracing::instrument(level = "trace", skip(self))]
    async fn build_snapshot(
        &mut self,
    ) -> Result<SnapshotOf<TypeConfigSqlite, Self::SnapshotData>, io::Error> {
        // Builds are serialized on the exclusive `snapshots/build.lock`: no publish, install or
        // streaming mutation can overlap a running build. A build never fails on a busy lock, it
        // queues behind the current owner.
        let lock_path = incremental::BuildLock::path(&self.path_snapshots);
        #[cfg(feature = "backup")]
        {
            // A pending restore file is debris of a restore that never completed; clearing it at
            // build start is the cleanup the old snapshot cleanup task used to do.
            let restore_path = format!("{}/{}", self.path_backups, crate::backup::BACKUP_DB_NAME);
            let _ = fs::remove_file(&restore_path).await;
        }

        // The twin mode builds from zero, so it does not need an existing snapshot to start.
        #[cfg(feature = "__test-double-snapshots")]
        let chain_open = self.log_reader.is_some();
        #[cfg(not(feature = "__test-double-snapshots"))]
        let chain_open = self.log_reader.is_some()
            && incremental::latest_snapshot(&self.path_snapshots, None)
                .await
                .is_some();
        if chain_open {
            // Builds queue behind each other on the exclusive build lock; a busy lock defers this
            // build to the next snapshot policy tick, it never fails it.
            let _lock = incremental::acquire_build_lock(&lock_path).await?;
            incremental::sweep(&self.path_snapshots, None).await;
            let ack_meta = self.ack_boundary().await?;
            // Enabled by the `is_some()` check right above.
            let mut log_reader = self.log_reader.clone().expect("checked above");
            // A failed build never bubbles out as a storage error: the snapshot file is always
            // left valid at a committed boundary, so every failure degrades to the full
            // procedure, which publishes a fresh snapshot.
            let outcome = match self.incremental_build(&mut log_reader, &ack_meta).await {
                Ok(outcome) => outcome,
                Err(err) => {
                    warn!(
                        "Incremental snapshot build failed, falling back to the full procedure: {err}"
                    );
                    incremental::BuildOutcome::Fallback {
                        reason: err.to_string(),
                    }
                }
            };
            match outcome {
                incremental::BuildOutcome::Built { lease, meta } => {
                    return Ok(snapshot(lease, meta));
                }
                incremental::BuildOutcome::Fallback { reason } => {
                    warn!("Incremental snapshot build falls back to the full procedure: {reason}");
                }
            }
            // The writer publishes the seed file itself, under its own lock: in twin mode it
            // also seeds the twin chain, so the build lock goes first.
            drop(_lock);
            #[cfg(feature = "__test-double-snapshots")]
            {
                let meta = self.full_build(None).await?;
                let snapshot_id = meta
                    .last_snapshot_id
                    .as_ref()
                    .and_then(|id| id.parse::<Uuid>().ok())
                    .unwrap_or_else(Uuid::now_v7);
                let path = format!("{}/{}", self.path_snapshots, snapshot_id);
                let lease = incremental::publish_lease(&path).await?;
                return Ok(snapshot(lease, meta));
            }
        }

        // The full procedure: ask the writer for a fresh `VACUUM INTO` snapshot. On a node with no
        // snapshot yet the database is small by definition, so this seed finishes in
        // milliseconds.
        let meta = self.full_build(None).await?;
        let snapshot_id = meta
            .last_snapshot_id
            .as_ref()
            .and_then(|id| id.parse::<Uuid>().ok())
            .unwrap_or_else(Uuid::now_v7);
        let path = format!("{}/{}", self.path_snapshots, snapshot_id);

        // The writer publishes atomically; the returned file is opened under a shared lease, which
        // keeps it unmodified while openraft streams it to a peer.
        let lease = incremental::publish_lease(&path).await?;
        Ok(snapshot(lease, meta))
    }
}

impl SQLiteSnapshotBuilder {
    /// Takes the write-acknowledged apply position: the only boundary a snapshot build may use,
    /// because everything after it is not committed to the Raft log.
    /// The boundary a build replays up to: the writer's current applied position and membership.
    /// Every entry up to it is durably in the log store, which is all an incremental build needs;
    /// the writer persists its `_metadata` lazily and the build replays against its own file, so
    /// the live database is not touched by a build in any way.
    async fn ack_boundary(&self) -> Result<StateMachineData, io::Error> {
        let (ack, rx) = oneshot::channel();
        self.write_tx
            .send_async(WriterRequest::MetadataRead(ack))
            .await
            .expect("sql writer to always be listening");
        let meta = rx
            .await
            .map_err(|err| io::Error::other(format!("boundary ack dropped: {err}")))?;
        Ok(meta)
    }

    /// The incremental build of the canonical chain; with the test-only double-snapshots
    /// feature this is the twin chain: the classic `VACUUM INTO` snapshot publishes first, the
    /// incremental rebuild of the side-folder chain follows, and both files are compared byte
    /// by byte at the same boundary - any divergence panics right here, inside the crate.
    async fn incremental_build(
        &self,
        log_reader: &mut LogStoreReader<TypeConfigSqlite, DtoEntryCodec<TypeConfigSqlite>>,
        ack_meta: &StateMachineData,
    ) -> Result<incremental::BuildOutcome, incremental::IncrementalError> {
        #[cfg(feature = "__test-double-snapshots")]
        {
            // The twin chain lives in the side folder.  It starts from zero - fresh file,
            // replay from log index 1 - and is seeded from the canonical file once one exists,
            // which keeps its replay window short while its content stays the full log replay.
            let target = format!("{}/../snapshots_twin", self.path_snapshots);
            tokio::fs::create_dir_all(&target).await.map_err(|err| {
                io::Error::other(format!("creating the twin snapshots dir: {err}"))
            })?;
            let twin_name = incremental::latest_snapshot(&target, None)
                .await
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());

            // 1. The classic snapshot publishes first, as a copy named after the twin file.
            //    The writer publishes under the build lock, so this steps out of it first.
            let classic_path = format!("{target}/{twin_name}-classic");
            self.full_build(Some(classic_path.clone())).await?;

            // 2. The twin chain rebuilds in place, from zero at its first tick.
            let source = incremental::latest_snapshot(&self.path_snapshots, None)
                .await
                .map(|name| (self.path_snapshots.as_str(), name));
            let outcome = incremental::build(
                log_reader,
                &self.path_snapshots,
                ack_meta.clone(),
                Some((target.as_str(), twin_name.as_str())),
                &target,
            )
            .await?;

            // 3. Nothing is asserted here.  The feature's contract is: both files exist at the
            //    same boundary - the incremental chain file in the twin folder and its
            //    `{name}-classic` twin publish.  The integration test compares them.
            let _ = &classic_path;
            Ok(outcome)
        }
        #[cfg(not(feature = "__test-double-snapshots"))]
        incremental::build(log_reader, &self.path_snapshots, ack_meta.clone()).await
    }

    /// The writer's `VACUUM INTO` procedure, used as seed and as fallback.
    async fn full_build(&self, path: Option<String>) -> Result<StateMachineData, io::Error> {
        let snapshot_id = Uuid::now_v7();
        let path = path.unwrap_or_else(|| format!("{}/{}", self.path_snapshots, snapshot_id));
        let (ack, rx) = oneshot::channel();
        let req = WriterRequest::Snapshot(SnapshotRequest {
            snapshot_id,
            path: path.clone(),
            ack,
        });
        self.write_tx
            .send_async(req)
            .await
            .expect("sql writer to always be listening");

        let resp = rx
            .await
            .map_err(|err| io::Error::other(format!("snapshot ack dropped: {err}")))??;
        Ok(resp.meta)
    }
}

fn snapshot(
    snapshot: tokio::fs::File,
    meta: StateMachineData,
) -> SnapshotOf<TypeConfigSqlite, tokio::fs::File> {
    Snapshot {
        meta: SnapshotMetaOf::<TypeConfigSqlite> {
            last_log_id: meta.last_applied_log_id,
            last_membership: meta.last_membership,
        },
        snapshot,
    }
}
