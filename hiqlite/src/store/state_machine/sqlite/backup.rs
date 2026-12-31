//! Backup creation, triggered from `QueryWrite::Backup` entries in the Raft log.
//!
//! The backup itself runs as a background task spawned by `StateMachineSqlite::trigger_backup`,
//! so it never blocks the apply path or the writer task. The build reuses the incremental
//! snapshot builder: it syncs a snapshot to the latest writer-acknowledged WAL position, copies
//! the file into the backups folder, resets the Raft metadata inside the copy, and publishes it
//! with an atomic rename. Optionally the file is pushed to S3 and expired local backups are
//! reaped.
//!
//! A dedup window prevents replayed entries after a restart, or multiple triggers within a short
//! timeframe, from creating backups back-to-back after a successful local backup. The window lives
//! here instead of the writer task so triggering a backup never round-trips through it.

use crate::store::state_machine::sqlite::snapshot_builder::SQLiteSnapshotBuilder;
use crate::store::state_machine::sqlite::state_machine::{StateMachineData, StateMachineSqlite};
use crate::store::state_machine::sqlite::writer;
use crate::{Error, NodeId};
use jiff::{SignedDuration, Timestamp};
use openraft::storage::RaftStateMachine;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
#[cfg(feature = "s3")]
use tokio::time;
use tokio::{fs, task};
use tracing::{error, info};

/// The dedup window for backup triggers, in seconds. A second trigger inside this window after a
/// successful one is answered as a duplicate and skipped.
const BACKUP_DEDUP_WINDOW_SECS: i64 = 60;

/// Shared dedup state for backup triggers. The state machine holds one clone and the background
/// backup task holds another. The window is installed only after a local backup succeeds, so a
/// failed attempt cannot make a later caller look successful.
#[derive(Clone, Default, Debug)]
pub(crate) struct BackupDedup {
    run_lock: Arc<tokio::sync::Mutex<()>>,
    ts_last: Arc<tokio::sync::Mutex<Option<Timestamp>>>,
}

impl BackupDedup {
    /// Returns `true` when a successful backup is already inside the dedup window.
    async fn check(&self) -> bool {
        let guard = self.ts_last.lock().await;
        let now = Timestamp::now();
        let duplicate = match *guard {
            Some(ts) => now
                .saturating_sub(SignedDuration::from_secs(BACKUP_DEDUP_WINDOW_SECS))
                .is_ok_and(|cutoff| ts > cutoff),
            None => false,
        };
        if duplicate {
            info!("Received duplicate backup request within the last 60 seconds - ignoring it");
        }
        duplicate
    }

    /// Installs the dedup window after a local backup succeeds.
    async fn mark_success(&self) {
        *self.ts_last.lock().await = Some(Timestamp::now());
    }
}

impl StateMachineSqlite {
    /// Trigger a backup from a `QueryWrite::Backup` entry. Runs cheap async pre-checks first and
    /// returns a meaningful result to the client, then spawns the backup creation as a background
    /// task. The apply path never waits for the backup itself, and the writer task is not involved
    /// at all.
    pub(crate) async fn trigger_backup(&mut self, node_id: NodeId, ts: i64) -> Result<(), Error> {
        let mut builder = self.get_snapshot_builder().await;
        let waiter = self.backup_status.take_waiter(node_id, ts);

        // Pre-check: the backups folder must exist and be a directory. Without it the background
        // task would fail on the first file operation, and the client would only learn about it
        // through the backup status instead of this response.
        let precheck = match fs::metadata(&builder.path_backups).await {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(Error::Error("backups path is not a directory".into())),
            Err(err) => Err(Error::Error(
                format!("backups folder not accessible: {err}").into(),
            )),
        };
        if let Err(err) = precheck {
            let file = crate::backup::backup_file_name(&self.backup_file_prefix, node_id, ts);
            error!("Backup pre-check failed for {file}: {err}");
            self.backup_status.backup_failed(&file, &err).await;
            if let Some(waiter) = waiter {
                let _ = waiter.send(Err(Error::Error(err.to_string().into())));
            }
            return Err(err);
        }

        let dedup = self.backup_dedup.clone();
        let this_node = self.this_node;
        let file_prefix = self.backup_file_prefix.clone();
        let keep_for = self.local_backup_keep_for;
        let backup_status = self.backup_status.clone();
        #[cfg(feature = "s3")]
        let s3_config = self.s3_config.clone();

        task::spawn(async move {
            if let Err(err) = builder
                .create_backup(
                    this_node,
                    node_id,
                    ts,
                    &file_prefix,
                    keep_for,
                    #[cfg(feature = "s3")]
                    s3_config,
                    backup_status,
                    dedup,
                    waiter,
                )
                .await
            {
                error!("Background backup creation failed: {err:?}");
            }
        });

        Ok(())
    }
}

impl SQLiteSnapshotBuilder {
    /// Creates a backup from the latest snapshot, building it up to the latest acknowledged
    /// position first. The snapshot build reuses the incremental path with its classic fallback.
    ///
    /// Only the node that requested the backup (`this_node == node_id`) pushes the file to S3,
    /// when an S3 config is present. Every other node watches the bucket for the object to show
    /// up, exactly like the writer's old inline path did. The local cleanup of expired backups is
    /// spawned before the optional S3 push or watch, so neither waits for the other. The backup
    /// itself is already spawned as a background task by the caller.
    #[allow(clippy::too_many_arguments)]
    async fn create_backup(
        &mut self,
        this_node: NodeId,
        node_id: NodeId,
        ts: i64,
        file_prefix: &str,
        local_backup_keep_for: Duration,
        #[cfg(feature = "s3")] s3_config: Option<Arc<crate::s3::S3Config>>,
        backup_status: Arc<crate::backup::BackupStatus>,
        dedup: BackupDedup,
        waiter: Option<oneshot::Sender<Result<(), Error>>>,
    ) -> Result<(), Error> {
        let file = crate::backup::backup_file_name(file_prefix, node_id, ts);
        let target_folder = self.path_backups.clone();
        let path_full = format!("{target_folder}/{file}");
        let path_temp = format!("{path_full}~");

        {
            // One local backup at a time: a replayed entry or a lagging follower's second entry
            // waits here, then sees the dedup window opened by the first success.
            let _run = dedup.run_lock.lock().await;
            if dedup.check().await {
                if let Some(waiter) = waiter {
                    let _ = waiter.send(Ok(()));
                }
                return Ok(());
            }

            if let Err(err) = self.create_backup_inner(&path_full, &path_temp).await {
                error!("Error creating backup: {err:?}");
                if let Err(cleanup_err) = Self::remove_backup_temp(&path_temp, true).await {
                    error!("Error cleaning backup temp {path_temp}: {cleanup_err}");
                }
                backup_status.backup_failed(&file, &err).await;
                if let Some(waiter) = waiter {
                    let _ = waiter.send(Err(Error::Error(err.to_string().into())));
                }
                return Err(err);
            }

            dedup.mark_success().await;
            info!("Database backup finished: {path_full}");
            backup_status.backup_ok(&file).await;
            if let Some(waiter) = waiter {
                let _ = waiter.send(Ok(()));
            }
        }

        // Local cleanup is independent of the optional S3 push or watch.
        let cleanup_prefix = file_prefix.to_string();
        task::spawn(async move {
            if let Err(err) = crate::backup::backup_local_cleanup(
                target_folder,
                local_backup_keep_for,
                &cleanup_prefix,
            )
            .await
            {
                error!("Error during local backup cleanup: {err:?}");
            }
        });

        // Only the node that requested the backup pushes to S3; every other node watches the
        // bucket for the object once its own local backup is done.
        #[cfg(feature = "s3")]
        if let Some(s3) = s3_config {
            if this_node == node_id {
                info!("Background task for database encryption and S3 backup push started");
                let mut attempt = 0;
                loop {
                    attempt += 1;
                    match s3.push(&path_full, &file).await {
                        Ok(()) => {
                            info!("Push backup to S3 has been finished");
                            backup_status.s3_confirmed(&file, ts).await;
                            break;
                        }
                        Err(err) if attempt < 10 => {
                            error!(
                                "Error pushing Backup to S3 (attempt {attempt}/10): {err} - retrying",
                            );
                            time::sleep(Duration::from_secs(5 * attempt)).await;
                        }
                        Err(err) => {
                            error!(
                                "Error pushing Backup to S3 after {attempt} attempts: {err} - \
                                the backup exists locally but not offsite"
                            );
                            backup_status.s3_failed(&file, &err.to_string()).await;
                            break;
                        }
                    }
                }
            } else {
                // A backup entry replayed after a restart is older than the watch window, and its
                // object may be gone by retention, so it is not watched.
                let now = Timestamp::now().as_second();
                if now - ts
                    < i64::try_from(crate::backup::S3_CONFIRM_TIMEOUT.as_secs()).unwrap_or(i64::MAX)
                {
                    crate::backup::await_s3_backup(s3, backup_status, file, ts).await;
                }
            }
        }

        Ok(())
    }

    /// Removes a backup temp database and its SQLite sidecars outside the async executor.
    async fn remove_backup_temp(path: &str, include_main: bool) -> Result<(), Error> {
        let task_path = path.to_string();
        task::spawn_blocking(move || {
            super::remove_sqlite_files_blocking(Path::new(&task_path), include_main)
        })
        .await
        .map_err(|err| Error::Error(format!("backup temp cleanup task panicked: {err}").into()))?
        .map_err(|err| Error::Error(format!("remove backup temp {path}: {err}").into()))
    }

    /// The file-level work of `create_backup`: build the snapshot up to the latest
    /// acknowledged position, copy it into the backups folder while holding the snapshot folder
    /// lock, reset the Raft metadata inside the copy, and publish it with an atomic rename.
    async fn create_backup_inner(&mut self, path_full: &str, path_temp: &str) -> Result<(), Error> {
        Self::remove_backup_temp(path_temp, true).await?;
        let source_path = self
            .copy_snapshot_for_backup(path_temp)
            .await
            .map_err(|err| {
                Error::Error(format!("snapshot build for backup failed: {err}").into())
            })?;
        info!("Creating database backup from snapshot {source_path} into {path_full}");

        // Reset the Raft metadata inside the backup copy, sync it, publish it with an atomic
        // rename and sync the backups directory, all in one blocking task. A backup must not
        // carry the live node's log position, or a restore would try to resume from a foreign log.
        let temp = path_temp.to_string();
        let full = path_full.to_string();
        task::spawn_blocking(move || -> Result<(), Error> {
            let backup = rusqlite::Connection::open(&temp)?;
            writer::persist_metadata(&backup, &StateMachineData::default())?;
            backup.close().map_err(|(_, err)| err)?;
            // Closing normally checkpoints and removes these, but never publish a temp main file
            // while a sidecar from this open could still be present.
            super::remove_sqlite_files_blocking(Path::new(&temp), false).map_err(|err| {
                Error::Error(format!("remove backup temp sidecars {temp}: {err}").into())
            })?;

            Self::sync_file_bytes_blocking(&temp)
                .map_err(|err| Error::Error(format!("sync backup temp file: {err}").into()))?;
            std::fs::rename(&temp, &full)
                .map_err(|err| Error::Error(format!("publish backup {full}: {err}").into()))?;
            if let Some(parent) = Path::new(&full).parent() {
                Self::fsync_dir_blocking(&parent.to_string_lossy())
                    .map_err(|err| Error::Error(format!("sync backups dir: {err}").into()))?;
            }

            Ok(())
        })
        .await
        .map_err(|err| Error::Error(format!("backup metadata reset task panicked: {err}").into()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backup_copy_removes_stale_sqlite_sidecars() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("hiqlite-backup-sidecars-{}", uuid::Uuid::now_v7()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let source = dir.join("source.sqlite");
        let temp = dir.join("backup.sqlite~");
        {
            let conn = rusqlite::Connection::open(&source).unwrap();
            conn.execute(
                "CREATE TABLE _metadata (key TEXT PRIMARY KEY, data BLOB NOT NULL)",
                [],
            )
            .unwrap();
            writer::persist_metadata(&conn, &StateMachineData::default()).unwrap();
            conn.execute("CREATE TABLE items (id INTEGER)", []).unwrap();
            conn.execute("INSERT INTO items VALUES (42)", []).unwrap();
        }

        tokio::fs::write(&temp, b"old main file").await.unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut path = temp.as_os_str().to_owned();
            path.push(suffix);
            tokio::fs::write(path, b"stale sidecar").await.unwrap();
        }

        SQLiteSnapshotBuilder::copy_snapshot_file(source.to_str().unwrap(), temp.to_str().unwrap())
            .await
            .unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut path = temp.as_os_str().to_owned();
            path.push(suffix);
            assert!(
                !std::path::PathBuf::from(path).exists(),
                "stale SQLite sidecar {suffix} survived the copy"
            );
        }

        let backup = rusqlite::Connection::open(&temp).unwrap();
        writer::persist_metadata(&backup, &StateMachineData::default()).unwrap();
        let integrity: String = backup
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let value: i64 = backup
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, 42);
        drop(backup);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn dedup_opens_only_after_a_successful_backup() {
        let dedup = BackupDedup::default();

        assert!(
            !dedup.check().await,
            "a new trigger has no successful backup"
        );
        assert!(
            !dedup.check().await,
            "checking an in-flight trigger must not open the window"
        );

        dedup.mark_success().await;
        assert!(
            dedup.check().await,
            "a successful local backup opens the window"
        );
    }
}
