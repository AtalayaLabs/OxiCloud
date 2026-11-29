//! Service that deletes app-password rows that are provably dead.
//!
//! Plan: `docs/plan/app-password-lifecycle.md`.
//!
//! **Two rules, and neither mentions `active`.** That is the whole reason
//! the previous `delete_expired` — `WHERE (active = FALSE) OR expired` —
//! was removed rather than wired up here: `active = FALSE` is the
//! user-facing PAUSE, so collecting on it would silently discard
//! credentials someone deliberately kept. A disabled row leaves only when
//! it also goes quiet or was never used.
//!
//! - **quiet past its window, plus a grace period.** The grace exists so a
//!   user can see WHY a client stopped working and re-enable or rotate,
//!   rather than finding the row gone.
//! - **never used, past the shorter window.** No grace on this one: a
//!   credential that never once authenticated has no client to
//!   inconvenience, which is why its window is short to begin with.
//!
//! **This is hygiene, not enforcement**, and the distinction matters for
//! reading the counters. Idleness is enforced in the two Basic-auth
//! queries, so a quiet credential is already refused before this job ever
//! runs. If it were only collected here, using a dormant credential would
//! move `last_used_at` and resurrect it — and the row this job exists to
//! remove would never be caught.
//!
//! A zero count is therefore the normal, healthy result, and an operator
//! should not read it as a broken job.

use std::sync::Arc;
use std::time::Instant;
use tracing::{error, info};

use crate::application::ports::auth_ports::{AppPasswordStoragePort, DeadSweep, IdlePolicy};
use crate::common::errors::DomainError;
use crate::infrastructure::repositories::pg::AppPasswordPgRepository;
use crate::infrastructure::scheduler::{JobHandler, JobOutcome, JobRegistry, JobRunArgs, Mutates};
use async_trait::async_trait;
use std::time::Duration;

pub const APP_PASSWORD_CLEANUP_JOB_NAME: &str = "app_password_cleanup";

pub struct AppPasswordCleanupService {
    repo: Arc<AppPasswordPgRepository>,
    policy: IdlePolicy,
    grace_days: u32,
    interval_hours: u64,
}

impl AppPasswordCleanupService {
    pub fn new(
        repo: Arc<AppPasswordPgRepository>,
        policy: IdlePolicy,
        grace_days: u32,
        interval_hours: u64,
    ) -> Self {
        Self {
            repo,
            policy,
            grace_days,
            interval_hours,
        }
    }

    /// Cadence as a `Duration`.
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_hours * 3600)
    }

    /// Register with the periodic-job scheduler, returning the same
    /// `Arc<Self>` for DI-style chaining.
    pub async fn register(self: Arc<Self>, registry: &JobRegistry) -> Arc<Self> {
        let interval = self.interval();
        registry.register(self.clone(), Some(interval), None).await;
        self
    }

    /// Run one sweep.
    ///
    /// `grace_override`:
    /// - `None` → the configured grace.
    /// - `Some(n)` → override, so a test can reach a credential without
    ///   waiting the grace out. `Some(0)` collapses it.
    ///
    /// Logs on both paths. A failure MUST reach the audit channel, and a
    /// successful run is logged even at zero because bulk deletion of
    /// credential rows is security-relevant enough to account for.
    pub async fn sweep(&self, grace_override: Option<u32>) -> Result<DeadSweep, DomainError> {
        let grace = grace_override.unwrap_or(self.grace_days);
        let grace_i32 = i32::try_from(grace).unwrap_or(i32::MAX);
        let start = Instant::now();

        match self.repo.delete_dead(self.policy, grace_i32).await {
            Ok(sweep) => {
                info!(
                    target: "audit",
                    event = "app_password.collected",
                    count = sweep.total(),
                    expired = sweep.expired,
                    never_used = sweep.never_used,
                    idle_days = self.policy.idle_days,
                    unused_days = self.policy.unused_days,
                    grace_days = grace,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "👮🏻‍♂️ Collected {} dead app password(s): {} quiet, {} never used",
                    sweep.total(),
                    sweep.expired,
                    sweep.never_used,
                );
                Ok(sweep)
            }
            Err(e) => {
                error!(
                    target: "audit",
                    event = "app_password.collect_failed",
                    grace_days = grace,
                    error = %e,
                    "App-password cleanup failed"
                );
                Err(e)
            }
        }
    }
}

#[async_trait]
impl JobHandler for AppPasswordCleanupService {
    fn name(&self) -> &str {
        APP_PASSWORD_CLEANUP_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Deletes app passwords that are provably dead: quiet past the idle \
         window plus a grace period, or never used since creation. Never \
         collects a credential for being DISABLED — that is a deliberate \
         pause by its owner. Idleness is already enforced at authentication, \
         so this is hygiene; a zero count is the healthy result."
    }

    fn mutates(&self) -> Mutates {
        Mutates::Always
    }

    fn parameters(&self) -> &'static [crate::infrastructure::scheduler::JobParam] {
        use crate::infrastructure::scheduler::JobParam;
        const PARAMS: &[JobParam] = &[JobParam::boolean(
            "force",
            false,
            "Collapse the post-expiry grace window to zero for this run. \
             The configured grace is not changed, and the idle windows are \
             not affected — a credential still has to be quiet or unused \
             before any grace applies.",
        )];
        PARAMS
    }

    /// One sweep. `count` on the outcome is the total rows deleted, with
    /// the per-reason split in `extra` — a single total cannot tell an
    /// operator whether credentials are being abandoned at pairing time or
    /// dying of old age.
    async fn run(&self, args: &JobRunArgs) -> JobOutcome {
        let force = args.get_bool("force");
        let grace_override = if force { Some(0) } else { None };
        let effective_grace = grace_override.unwrap_or(self.grace_days);

        match self.sweep(grace_override).await {
            Ok(sweep) => JobOutcome::ok_with(
                sweep.total(),
                serde_json::json!({
                    "expired": sweep.expired,
                    "never_used": sweep.never_used,
                    "idle_days": self.policy.idle_days,
                    "unused_days": self.policy.unused_days,
                    "grace_days": effective_grace,
                    "forced": force,
                }),
            ),
            Err(e) => JobOutcome::err(format!("app password cleanup failed: {e}")),
        }
    }
}
