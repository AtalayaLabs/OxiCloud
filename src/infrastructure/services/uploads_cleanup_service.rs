//! Expiring chunked-upload sessions, as a job rather than a detached
//! task.
//!
//! **Why this was promoted.** The sweep used to be a `tokio::spawn` at
//! `ChunkedUploadService` construction, ticking hourly on a hand-rolled
//! `tokio::time::interval`. That gave it no admin trigger, no run
//! history, no findings and no visible progress — the exact situation
//! `spawn_legacy_rechunk` was promoted out of when it became
//! `backend_rechunk`, and the argument transfers without modification.
//!
//! It arguably matters more here. The failure this guards is the one
//! `storage_cleanup_check.sh` names outright — *"which under sustained
//! sync workloads is the classic 'disk fills up over the weekend'
//! failure mode"* — and an operator watching that happen had no way to
//! ask how many sessions were reaped, how many unlinks failed, or
//! whether the loop was running at all. Now all three are on the run.
//!
//! **Why not a recoverable job.** `backend_rechunk` is recoverable
//! because it walks a database cursor that survives a restart. This
//! walks an in-memory `DashMap` and a directory listing: there is no
//! cursor to persist, and a pass that stopped halfway is simply redone
//! an hour later at no cost. A plain [`JobHandler`] with counts in the
//! outcome is the honest shape, and it answers the three questions
//! above.
//!
//! One deviation from `docs/plan/failure-classification-and-satellite-lifecycles.md`
//! Part C, which asked for the per-session failures as *findings*:
//! findings belong to runs in `jobs.run_findings`, which only the
//! recoverable engine writes. Rather than make the job recoverable for
//! the sake of a finding row, the failures are an audited event with a
//! stable `reason` plus a count on the run — the same information,
//! reachable the same two ways (audit log, run history).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;

use crate::infrastructure::scheduler::{JobHandler, JobOutcome, JobRegistry, JobRunArgs, Mutates};
use crate::infrastructure::services::chunked_upload_service::{
    ChunkedUploadService, UploadSession,
};
use crate::infrastructure::services::nextcloud_chunked_upload_service::NextcloudChunkedUploadService;

pub struct UploadsCleanup {
    /// The live map, shared with the service rather than copied — the
    /// job must see sessions created after it was registered.
    sessions: Arc<DashMap<String, UploadSession>>,
    temp_base_dir: PathBuf,
}

impl UploadsCleanup {
    pub const JOB_NAME: &'static str = "uploads_cleanup";

    pub fn new(sessions: Arc<DashMap<String, UploadSession>>, temp_base_dir: PathBuf) -> Self {
        Self {
            sessions,
            temp_base_dir,
        }
    }

    /// Hourly, matching the interval the detached task used. Sessions
    /// expire after 24 h, so the cadence only bounds how long a dead
    /// session's bytes sit on disk — an hour of slack on a 24 h window.
    fn interval() -> Duration {
        Duration::from_secs(3600)
    }

    pub async fn register(self: Arc<Self>, registry: &JobRegistry) -> Arc<Self> {
        registry
            .register(self.clone(), Some(Self::interval()), None)
            .await;
        self
    }
}

#[async_trait]
impl JobHandler for UploadsCleanup {
    fn name(&self) -> &str {
        Self::JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Removes chunked-upload sessions past their 24 h expiry window and \
         their chunk directories, plus orphaned directories under the \
         upload root that no live session claims and NextCloud upload \
         sessions idle for 24 h. Without it, abandoned \
         uploads accumulate on disk — the classic 'disk fills up over the \
         weekend' failure under sustained sync load. Replaces an hourly \
         background task that had no run history and no way to report \
         what it had done."
    }

    fn mutates(&self) -> Mutates {
        // Always: removing expired sessions IS the job, and there is no
        // discovery-only mode worth having — the same reasoning
        // `job_runs_cleanup` and `backend_reclaim` carry.
        Mutates::Always
    }

    async fn run(&self, _args: &JobRunArgs) -> JobOutcome {
        let report = ChunkedUploadService::cleanup_once(&self.sessions, &self.temp_base_dir).await;
        let (nc_removed, nc_failures) = NextcloudChunkedUploadService::sweep_abandoned(
            &self
                .temp_base_dir
                .join(NextcloudChunkedUploadService::SUBDIR),
        )
        .await;

        // `count` is what was reclaimed; the breakdown goes in `extra`.
        // A pass that failed every unlink still reports `ok` — the job
        // ran and did what it could — but `failures` is non-zero and the
        // audit lines name each path, which is the difference between
        // "nothing to do" and "nothing worked".
        JobOutcome::ok_with(
            report.sessions_expired + report.orphan_dirs_removed + nc_removed,
            serde_json::json!({
                "sessions_expired":    report.sessions_expired,
                "orphan_dirs_removed": report.orphan_dirs_removed,
                "nc_sessions_removed": nc_removed,
                "failures":            report.failures + nc_failures,
                "sessions_live":       self.sessions.len(),
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::SystemTime;

    fn set_mtime(path: &Path, to: SystemTime) {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_WRITE_ATTRIBUTES + FILE_FLAG_BACKUP_SEMANTICS: opens
            // directories too.
            options.access_mode(0x0100).custom_flags(0x0200_0000);
        }
        options.open(path).unwrap().set_modified(to).unwrap();
    }

    /// The sweep skipped the `nextcloud/` tree as "not ours", so an abandoned
    /// NC upload stayed on disk forever. An old directory whose chunk was
    /// rewritten recently is a running upload and must survive.
    #[tokio::test]
    async fn abandoned_nextcloud_sessions_are_swept_and_active_ones_kept() {
        let base = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - Duration::from_secs(25 * 3600);
        let session = |name: &str, chunk_mtime: SystemTime, dir_mtime: SystemTime| {
            let dir = base.path().join("nextcloud/alice").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("00001"), b"data").unwrap();
            set_mtime(&dir.join("00001"), chunk_mtime);
            set_mtime(&dir, dir_mtime);
            dir
        };
        let abandoned = session("abandoned", old, old);
        let rewritten = session("rewritten", SystemTime::now(), old);
        let fresh = session("fresh", old, SystemTime::now());

        let job = UploadsCleanup::new(Arc::new(DashMap::new()), base.path().to_path_buf());
        let JobOutcome::Ok { count, extra } = job.run(&JobRunArgs::default()).await else {
            panic!("the job must succeed");
        };

        assert!(!abandoned.exists(), "the abandoned session survived");
        assert!(rewritten.exists() && fresh.exists());
        assert_eq!(count, 1);
        assert_eq!(extra["nc_sessions_removed"], 1);
        assert_eq!(extra["failures"], 0);
    }

    /// A client may complete an upload after a day; the sweep must not delete
    /// the chunks while they are read.
    #[tokio::test]
    async fn a_session_being_completed_is_not_swept() {
        let base = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - Duration::from_secs(25 * 3600);
        let root = base.path().join(NextcloudChunkedUploadService::SUBDIR);
        let svc = NextcloudChunkedUploadService::new(root.clone());
        svc.create_session("alice", "late").await.unwrap();
        let session = root.join("alice").join("late");
        std::fs::write(session.join("00001"), b"data").unwrap();
        set_mtime(&session.join("00001"), old);
        set_mtime(&session, old);

        let claim = svc.claim_session("alice", "late").await.unwrap();
        let job = UploadsCleanup::new(Arc::new(DashMap::new()), base.path().to_path_buf());
        job.run(&JobRunArgs::default()).await;
        assert_eq!(claim.chunks().await.unwrap().1, 4);

        drop(claim);
        job.run(&JobRunArgs::default()).await;
        assert!(!session.exists());
    }

    #[tokio::test]
    async fn a_missing_nextcloud_tree_is_not_a_failure() {
        let base = tempfile::tempdir().unwrap();
        let job = UploadsCleanup::new(Arc::new(DashMap::new()), base.path().to_path_buf());
        let JobOutcome::Ok { count, extra } = job.run(&JobRunArgs::default()).await else {
            panic!("the job must succeed");
        };
        assert_eq!((count, extra["failures"].as_u64()), (0, Some(0)));
    }
}
