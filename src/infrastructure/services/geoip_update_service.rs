//! Fetching the IP→country database: the logic behind both
//! `oxicloud geoip update` and the optional `geoip_update` job.
//!
//! **One code path, two doors.** The CLI is for an operator acting now or
//! in an air-gapped deployment; the job is for a server told to keep itself
//! current. They must perform the SAME download, the same verification and
//! the same swap — two implementations of an atomic file replacement is how
//! one of them ends up subtly wrong.
//!
//! Design: `docs/plan/ip-geolocation.md`.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Utc};

use crate::infrastructure::scheduler::{JobHandler, JobOutcome, JobRegistry, JobRunArgs};
use crate::infrastructure::services::ip_geolocation_service::IpGeoLocationService;

/// DB-IP publishes one file per calendar month, named for that month.
const DBIP_URL_TEMPLATE: &str = "https://download.db-ip.com/free/dbip-country-lite-{month}.mmdb.gz";

/// Refuse a response that is implausibly small or large before unpacking it.
/// The December 2026 file is 4.2 MB gzipped; the bounds are wide enough to
/// survive years of growth and tight enough to reject an error page saved as
/// a database.
const MIN_COMPRESSED_BYTES: u64 = 512 * 1024;
const MAX_COMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

/// What an install produced, for the caller to report however it likes.
pub struct Installed {
    pub bytes: u64,
    pub build_epoch: u64,
    pub database_type: String,
    /// `true` when a previous generation was kept as `<path>.old`.
    pub kept_previous: bool,
}

/// Why a run did no work. Not a failure — the caller reports it as success.
pub enum Skipped {
    /// The database in place is younger than the caller's window.
    WithinMaxAge { build_epoch: u64 },
    /// The database in place was built in the current month, so it IS the
    /// newest release DB-IP can have published.
    AlreadyCurrentRelease { build_epoch: u64 },
}

pub enum Outcome {
    Installed(Installed),
    Skipped(Skipped),
}

/// Resolves the target path from an explicit value or the environment.
pub fn target_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    explicit
        .or_else(|| {
            std::env::var("OXICLOUD_GEOIP_DATABASE_PATH")
                .ok()
                .map(PathBuf::from)
        })
        .ok_or_else(|| {
            "no target path: pass --path, or set OXICLOUD_GEOIP_DATABASE_PATH (the server \
             reads the same variable, so setting it is what enables the feature)"
                .to_string()
        })
}

/// Does the database at `path` already hold the current month's release?
///
/// **The month IS the version.** DB-IP names each file for its month and
/// builds it on the 1st, so a database whose `build_epoch` falls in the
/// current month cannot be superseded by anything published yet. Comparing
/// months therefore answers "is a newer release out?" with NO network call —
/// which is what makes frequent polling free, and frequent polling is what
/// keeps staleness near the publication lag instead of near the poll period.
///
/// `false` when the file is missing, unreadable, or from an earlier month.
pub fn holds_current_release(path: &Path, now: DateTime<Utc>) -> Option<u64> {
    let svc = IpGeoLocationService::open(path).ok()?;
    let epoch = svc.build_epoch();
    let built = DateTime::from_timestamp(epoch as i64, 0)?;
    // `>=` rather than `==`: a file from a LATER month than ours means the
    // clock is behind, not that a newer release exists, and re-downloading
    // would replace good data with older data.
    ((built.year(), built.month()) >= (now.year(), now.month())).then_some(epoch)
}

/// Download, verify and swap in the database.
///
/// `max_age_days` makes this a no-op when the file in place is younger —
/// for a START-UP run, where the point is to bootstrap an empty deployment
/// without re-downloading on every restart. A SCHEDULED run must NOT pass
/// it: skipping while the data is merely young defeats the whole purpose of
/// polling often, which is to notice a new release quickly.
pub async fn run(
    path: &Path,
    url: Option<String>,
    max_age_days: Option<u32>,
    check_release_month: bool,
    now: DateTime<Utc>,
) -> Result<Outcome, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }

    // Fresh enough? Then no network work at all. Checked by OPENING the
    // existing file, so a corrupt one is treated as absent and replaced
    // rather than trusted for its age.
    if let Some(days) = max_age_days.filter(|d| *d > 0)
        && let Ok(current) = IpGeoLocationService::open(path)
    {
        let built = current.build_epoch() as i64;
        if built > 0 && now.timestamp() - built < i64::from(days) * 24 * 60 * 60 {
            return Ok(Outcome::Skipped(Skipped::WithinMaxAge {
                build_epoch: current.build_epoch(),
            }));
        }
    }

    // Already the newest release that can exist? Also no network work. Only
    // meaningful against DB-IP's month-named files, so a caller fetching
    // from `--url` opts out.
    if check_release_month
        && url.is_none()
        && let Some(build_epoch) = holds_current_release(path, now)
    {
        return Ok(Outcome::Skipped(Skipped::AlreadyCurrentRelease {
            build_epoch,
        }));
    }

    // `.tmp` BESIDE the target, never in /tmp: the swap is a `rename`, which
    // is only atomic within one filesystem.
    let tmp = with_suffix(path, "tmp");
    let previous = with_suffix(path, "old");

    let (source, explicit) = match url {
        Some(u) => (u, true),
        None => (dbip_url(&month_of(now)), false),
    };

    let fetched = match download(&source, &tmp).await {
        Ok(n) => n,
        Err(first) if !explicit => {
            // A new month's file does not exist until DB-IP publishes it, so
            // the first days of a month 404 on the current name. Fall back
            // rather than fail: a scheduled job must not start erroring on
            // the 1st of every month.
            //
            // The first error is logged, not swallowed: when the fallback
            // ALSO fails, the operator needs both — "the current month 404s"
            // and "the previous month 404s" are different problems from
            // "the host cannot resolve DNS".
            let fallback = dbip_url(&month_before(now.year(), now.month()));
            tracing::info!(
                target: "oxicloud::geoip",
                error = %first,
                %fallback,
                "the current month's database is not published yet; falling back",
            );
            download(&fallback, &tmp).await?
        }
        Err(e) => return Err(e),
    };

    // Verified by the SERVER's own reader, which is the point: this either
    // opens and answers a probe, or nothing is swapped in. `.tmp` is left
    // for inspection on failure.
    let candidate = IpGeoLocationService::open(&tmp).map_err(|e| {
        format!(
            "downloaded {fetched} bytes to {} but it is not usable: {e}\n  left in place for inspection",
            tmp.display()
        )
    })?;
    let build_epoch = candidate.build_epoch();
    let database_type = candidate.database_type();
    drop(candidate);

    // Keep one previous generation, and never leave the path ABSENT: hard
    // link the current file aside, then `rename` over it. A reader holding
    // the old file keeps its inode either way, which is what makes the swap
    // safe under a running server.
    let kept_previous = if path.exists() {
        let _ = std::fs::remove_file(&previous);
        std::fs::hard_link(path, &previous)
            .map_err(|e| format!("cannot keep a copy at {}: {e}", previous.display()))?;
        true
    } else {
        false
    };
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("cannot move {} into place: {e}", tmp.display()))?;

    Ok(Outcome::Installed(Installed {
        bytes: fetched,
        build_epoch,
        database_type,
        kept_previous,
    }))
}

/// Streams `url` into `dest`, unpacking gzip when the URL names it.
async fn download(url: &str, dest: &Path) -> Result<u64, String> {
    let response = reqwest::Client::builder()
        .user_agent(concat!("OxiCloud/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("cannot build an HTTP client: {e}"))?
        .get(url)
        .send()
        .await
        .map_err(|e| format!("GET {url} failed: {e}"))?;

    if !response.status().is_success() {
        return Err(format!("GET {url} returned {}", response.status()));
    }
    if let Some(len) = response.content_length() {
        if len < MIN_COMPRESSED_BYTES {
            return Err(format!(
                "GET {url} returned only {len} bytes — too small to be a database (an error \
                 page, most likely)"
            ));
        }
        if len > MAX_COMPRESSED_BYTES {
            return Err(format!(
                "GET {url} returned {len} bytes, over the {MAX_COMPRESSED_BYTES} cap"
            ));
        }
    }

    let body = response
        .bytes()
        .await
        .map_err(|e| format!("reading {url} failed: {e}"))?;

    let written = if url.ends_with(".gz") {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&body[..])
            .read_to_end(&mut out)
            .map_err(|e| format!("{url} is not valid gzip: {e}"))?;
        std::fs::write(dest, &out).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        out.len() as u64
    } else {
        std::fs::write(dest, &body).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        body.len() as u64
    };
    Ok(written)
}

/// `path` with an extra extension — `db.mmdb` → `db.mmdb.tmp`.
///
/// Appends rather than replacing, so the target's own extension survives and
/// `foo.mmdb.old` cannot collide with a differently-named database beside it.
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".");
    s.push(suffix);
    PathBuf::from(s)
}

pub fn dbip_url(month: &str) -> String {
    DBIP_URL_TEMPLATE.replace("{month}", month)
}

pub fn month_of(now: DateTime<Utc>) -> String {
    format!("{:04}-{:02}", now.year(), now.month())
}

/// Split from the clock so the January case is testable: reading `now()`
/// means a test only ever exercises whichever rollback this month happens
/// to be.
pub fn month_before(year: i32, month: u32) -> String {
    let (y, m) = if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    };
    format!("{y:04}-{m:02}")
}

pub fn format_epoch(epoch: u64) -> String {
    DateTime::from_timestamp(epoch as i64, 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| format!("epoch {epoch}"))
}

/// The optional `geoip_update` job.
///
/// **Off unless scheduled.** Registered with `interval: None`, so it never
/// fires until an operator puts `geoip_update=<interval>` in
/// `OXICLOUD_JOBS_SCHEDULED`. That keeps the plan's decision intact — an
/// operator who refreshes GeoLite2 with MaxMind's own `geoipupdate` is never
/// fought by a downloader of ours — without a second enable flag to forget.
///
/// **Poll often; the check is free.** A scheduled run compares the local
/// database's build MONTH with the current month and does no network work
/// when they match, because DB-IP names each file for its month. So a short
/// interval costs nothing and caps staleness at the publication lag rather
/// than the poll period: with a 30-day poll, a release landing the day after
/// a run is only picked up 30 days later — ~59 days of stale data. Ed's
/// arithmetic, and the reason this does not simply take a long interval.
///
/// **No `max_age_days` here, deliberately.** Skipping while the data is
/// merely young would defeat frequent polling, which exists to notice a new
/// release quickly. That flag belongs to the start-up path, where its job is
/// to stop a restart loop re-downloading.
pub struct GeoipUpdateJob {
    path: PathBuf,
}

impl GeoipUpdateJob {
    pub const NAME: &'static str = "geoip_update";

    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Registers with NO interval — see the type docs on why the schedule is
    /// the opt-in.
    pub async fn register(
        self: std::sync::Arc<Self>,
        registry: &JobRegistry,
    ) -> std::sync::Arc<Self> {
        registry.register(self.clone(), None, None).await;
        self
    }
}

#[async_trait::async_trait]
impl JobHandler for GeoipUpdateJob {
    fn name(&self) -> &str {
        Self::NAME
    }

    /// Replaces a file on disk on every successful run, so NOT read-only.
    ///
    /// Left at the `Mutates::Never` default at first, which made the admin
    /// panel announce `lecture seule` for a job whose entire purpose is to
    /// write — Ed spotted it on his own instance. `Always` rather than
    /// `OnRepairOnly`: there is no flag involved, a plain run swaps the
    /// database.
    ///
    /// Note this is NOT the backend-write gate: that one guards the blob
    /// backend during a storage migration, and this job writes a local
    /// file, never an object. So it stays outside the gate while still
    /// declaring honestly that it changes state.
    fn mutates(&self) -> crate::infrastructure::scheduler::Mutates {
        crate::infrastructure::scheduler::Mutates::Always
    }

    /// Recoverable: a 404 on the 1st of the month, a DNS blip or a proxy
    /// hiccup is transient, and the retry-then-pause machinery is a better
    /// answer than a hard failure — the previous database keeps serving
    /// throughout either way.
    fn is_recoverable(&self) -> bool {
        true
    }

    async fn run(&self, _args: &JobRunArgs) -> JobOutcome {
        self.run_at(Utc::now()).await
    }
}

impl GeoipUpdateJob {
    async fn run_at(&self, now: DateTime<Utc>) -> JobOutcome {
        match run(&self.path, None, None, true, now).await {
            Ok(Outcome::Installed(installed)) => JobOutcome::ok_with(
                1,
                serde_json::json!({
                    "installed": true,
                    "bytes": installed.bytes,
                    "build_date": format_epoch(installed.build_epoch),
                    "database_type": installed.database_type,
                    "kept_previous": installed.kept_previous,
                }),
            ),
            // Not a failure: already holding the newest release there is.
            // Counted as 0 so the admin panel reads "nothing to do" rather
            // than implying a download happened.
            //
            // **The key is `skipped`, NOT `reason`.** `extra.reason` is the
            // RESERVED pause vocabulary — `recoverable.rs` writes it beside
            // `"paused": true`, and `jobVerdict`'s `stoppedReason` treats
            // ANY string `reason` on an `ok` outcome as "the job gave up",
            // because a retryable pause reports `ok` on the wire. Using it
            // for an informational message made the admin panel render this
            // successful no-op as stopped — Ed saw `Arrêté` on his own
            // instance for a run that had done exactly what it should.
            Ok(Outcome::Skipped(skipped)) => {
                let (skipped_because, epoch) = match skipped {
                    Skipped::AlreadyCurrentRelease { build_epoch } => {
                        ("already_current_release", build_epoch)
                    }
                    Skipped::WithinMaxAge { build_epoch } => ("within_max_age", build_epoch),
                };
                JobOutcome::ok_with(
                    0,
                    serde_json::json!({
                        "installed": false,
                        "skipped": skipped_because,
                        "build_date": format_epoch(epoch),
                    }),
                )
            }
            Err(e) => JobOutcome::err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap()
    }

    /// A successful no-op must NOT carry `extra.reason`.
    ///
    /// `extra.reason` is the pause vocabulary: `recoverable.rs` writes it
    /// beside `"paused": true`, and the panel's `stoppedReason` treats any
    /// string `reason` on an `ok` outcome as "the job gave up", since a
    /// retryable pause legitimately reports `ok`. Putting an informational
    /// message there rendered this job as `Arrêté` on a live instance for a
    /// run that had done exactly the right thing.
    ///
    /// Pinned at the OUTCOME, not the wording, because the collision is
    /// about the key and nothing else checks it.
    #[tokio::test]
    async fn a_skipped_run_reports_skipped_not_reason() {
        // Two separate guards, because this test reached the NETWORK and
        // overwrote the committed fixture with a real DB-IP database from
        // 2027-01-01 on, which failed three other tests that read it.
        //
        // 1. A COPY, in a tempdir. Even if the clock logic is wrong again, the
        //    committed fixture cannot be touched — the blast radius is gone
        //    rather than merely avoided.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("geoip.mmdb");
        std::fs::copy("tests/fixtures/geoip-country-test.mmdb", &path).expect("copy fixture");

        // 2. The clock DERIVED from the fixture, never named. A database is
        //    by definition the current release at its own build date, so this
        //    cannot expire and a regenerated fixture needs no edit here.
        //
        //    A named date such as `at(2026, 12, 15)` is correct today, but it
        //    is tied to nothing: regenerate this fixture with a later build
        //    date and the month comparison fires again, the job fetches what
        //    it believes is a newer release, and the committed database is
        //    overwritten — the same failure, by the same mechanism, reached by
        //    a different trigger and just as silent.
        let built = IpGeoLocationService::open(&path)
            .expect("the fixture opens")
            .build_epoch();
        let now = DateTime::from_timestamp(built as i64, 0).expect("fixture build date is a time");

        let outcome = GeoipUpdateJob::new(path).run_at(now).await;

        let extra = serde_json::to_value(&outcome).expect("outcome serialises");
        let extra = extra
            .get("extra")
            .or_else(|| extra.get("Ok").and_then(|o| o.get("extra")))
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        assert!(
            extra.get("reason").is_none(),
            "`reason` is reserved for pauses; found {extra}"
        );
        assert_eq!(extra["skipped"], "already_current_release", "{extra}");
    }

    #[test]
    fn the_month_rolls_back_over_a_year_boundary() {
        // The fallback exists because a new month's file does not exist until
        // DB-IP publishes it, so a scheduled run 404s on the 1st. January
        // must ask for the PREVIOUS December: the naive `m - 1` gives
        // `2027-00`, a bug that appears once a year and is invisible the rest
        // of the time — which is exactly why it is pinned.
        assert_eq!(month_before(2027, 1), "2026-12");
        assert_eq!(month_before(2026, 12), "2026-11");
        assert_eq!(month_before(2026, 10), "2026-09");
    }

    #[test]
    fn the_url_names_the_month() {
        assert_eq!(month_of(at(2026, 12, 5)), "2026-12");
        assert_eq!(
            dbip_url("2026-12"),
            "https://download.db-ip.com/free/dbip-country-lite-2026-12.mmdb.gz"
        );
    }

    #[test]
    fn the_suffix_is_appended_so_the_target_extension_survives() {
        // `set_extension` would turn `dbip.mmdb` into `dbip.tmp`, which then
        // collides with any other database's `.tmp` in the same directory and
        // leaves a stray file that no longer looks related to its target.
        assert_eq!(
            with_suffix(Path::new("/var/lib/oxicloud/dbip.mmdb"), "tmp"),
            PathBuf::from("/var/lib/oxicloud/dbip.mmdb.tmp")
        );
    }

    #[test]
    fn a_missing_database_does_not_hold_the_current_release() {
        // The bootstrap case: nothing on disk means there IS work to do, so
        // a scheduled run must not mistake absence for being up to date.
        assert_eq!(
            holds_current_release(Path::new("/nonexistent/geoip.mmdb"), at(2026, 12, 5)),
            None
        );
    }

    #[test]
    fn the_committed_fixture_is_december_by_its_own_build_date() {
        // The month comparison is the whole optimisation — a scheduled run
        // does NO network work when the months match — so it is pinned
        // against a real file rather than a constructed epoch. The fixture
        // declares 2026-12-01.
        let fixture = Path::new("tests/fixtures/geoip-country-test.mmdb");

        assert!(
            holds_current_release(fixture, at(2026, 12, 31)).is_some(),
            "a December file must satisfy a December clock, including the last day"
        );
        assert!(
            holds_current_release(fixture, at(2026, 12, 1)).is_some(),
            "and the first"
        );
        assert_eq!(
            holds_current_release(fixture, at(2027, 1, 1)),
            None,
            "in January it is last month's release, so there is work to do"
        );
        // A clock BEHIND the file is not a reason to re-download: that would
        // replace good data with older data.
        assert!(
            holds_current_release(fixture, at(2026, 11, 20)).is_some(),
            "a file from the future means the clock is behind, not that a release exists"
        );
    }
}
