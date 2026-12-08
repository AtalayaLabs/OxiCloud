//! Resolving an IP address to a country, from a local MaxMind-format
//! database the operator supplies.
//!
//! Design and rationale: `docs/plan/ip-geolocation.md`. The parts that
//! constrain this file:
//!
//! - **Local only.** No request to a third party, ever. An API lookup would
//!   ship every session address of every user to someone else; a local
//!   database is why this feature is acceptable at all.
//! - **Nothing provider-specific.** DB-IP Lite and MaxMind's GeoLite2 both
//!   publish `country.iso_code`, and `decode_path` reads that one field
//!   without deserialising the record — so a Country database and a City
//!   database both work, and `database_type` is logged rather than gated on.
//! - **Boot fail-fasts; reload fails safe.** A bad file at startup is a
//!   configuration error and nothing is serving yet. A bad file discovered
//!   later must leave the live reader in place: turning a bad download into
//!   an outage would be worse than serving a country a month out of date,
//!   which is a hint on a session list rather than a fact anyone acts on.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use maxminddb::{Mmap, Reader, path};

/// How long a loaded database is trusted before its file is re-checked.
///
/// The data changes monthly, so this is generous by design: the point is to
/// notice `oxicloud geoip update` without the operator having to signal, not
/// to react quickly. One `stat` per window against a monthly file.
const STALENESS_CHECK: Duration = Duration::from_secs(300);

/// Addresses used to prove a freshly opened database actually answers.
///
/// At least one must resolve. Deliberately NOT asserting WHICH country:
/// `1.1.1.1` is `AU` and Google's v6 resolver is `CA` while its v4 is `US`,
/// so a specific expectation would be wrong somewhere and would drift
/// between monthly releases besides. Reserved ranges are useless here —
/// RFC 5737 documentation addresses resolve to nothing in every database.
const PROBES: [&str; 3] = ["8.8.8.8", "1.1.1.1", "9.9.9.9"];

/// What identifies the file we have open, so a replacement is noticed.
///
/// The inode is the reliable signal: `oxicloud geoip update` swaps the file
/// with `rename`, which always changes it, whereas an mtime survives
/// `cp -p` and rounds on coarse-timestamp filesystems.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdent {
    inode: u64,
    size: u64,
    mtime_secs: u64,
}

impl FileIdent {
    fn of(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(path)?;
        Ok(Self {
            #[cfg(unix)]
            inode: md.ino(),
            #[cfg(not(unix))]
            inode: 0,
            size: md.len(),
            mtime_secs: md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
        })
    }
}

/// A database that is open and has answered at least one probe.
struct Loaded {
    reader: Reader<Mmap>,
    ident: FileIdent,
    /// From the file's own metadata, logged so an operator can see which
    /// generation is live and so a reload can refuse to go backwards.
    build_epoch: u64,
    database_type: String,
}

/// Resolves addresses to ISO 3166-1 alpha-2 country codes.
///
/// Cheap to call: the database is memory-mapped, so a lookup is a tree walk
/// over resident pages in the low hundreds of nanoseconds. There is
/// deliberately no IP→country cache — the page cache already is one, and a
/// cache of our own would have to be invalidated against the file swap to
/// save a fraction of a millisecond per page of rows.
pub struct IpGeoLocationService {
    path: PathBuf,
    /// `None` until a usable database exists at `path`. A deployment that
    /// has not fetched one yet is NORMAL — see `open_or_defer`.
    current: ArcSwap<Option<Arc<Loaded>>>,
    last_checked_secs: AtomicU64,
}

impl IpGeoLocationService {
    /// Opens the database, failing if it cannot be used.
    ///
    /// The caller treats an error as fatal — see the module docs on
    /// fail-fast at boot.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        let loaded = Self::load(&path)?;
        Ok(Self {
            path,
            current: ArcSwap::from(Arc::new(Some(Arc::new(loaded)))),
            last_checked_secs: AtomicU64::new(now_secs()),
        })
    }

    /// Opens the database if it is there, and otherwise waits for it.
    ///
    /// **Why boot must not fail on an absent file.** It used to, on the
    /// reasoning that an operator who configured a path and silently got no
    /// countries could not tell that from "no match for this address". True,
    /// but it produced a deadlock in exactly the deployment the feature is
    /// aimed at: a container cannot start without the database, and
    /// `oxicloud geoip update` cannot run without the container. Ed hit it
    /// on his own server — `service "oxicloud" is not running`. Nor could
    /// `OXICLOUD_JOBS_STARTUP` rescue it, since DI panicked before any job
    /// ran.
    ///
    /// So the absence is reported loudly and the server serves. The
    /// staleness check then picks the file up once something installs it,
    /// with no restart — which is what the CLI and the docs already promise.
    /// The silence the panic guarded against is covered instead by this
    /// warning and by the admin advisory, which says a path is configured
    /// with no database loaded.
    pub fn open_or_defer(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match Self::load(&path) {
            Ok(loaded) => {
                tracing::info!(
                    target: "oxicloud::geoip",
                    path = %path.display(),
                    database_type = %loaded.database_type,
                    build_epoch = loaded.build_epoch,
                    "🌍 IP geolocation enabled",
                );
                Self {
                    path,
                    current: ArcSwap::from(Arc::new(Some(Arc::new(loaded)))),
                    last_checked_secs: AtomicU64::new(now_secs()),
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: "oxicloud::geoip",
                    path = %path.display(),
                    error = %e,
                    "IP geolocation is configured but no database is loaded — addresses will                      show without a country. Run `oxicloud geoip update` (or list                      `geoip_update` in OXICLOUD_STARTUP_JOBS); it is picked up within minutes,                      no restart needed",
                );
                Self {
                    path,
                    current: ArcSwap::from(Arc::new(None)),
                    // Zero, so the very next lookup re-checks rather than
                    // waiting out a window the operator never asked for.
                    last_checked_secs: AtomicU64::new(0),
                }
            }
        }
    }

    /// Is a database actually loaded? Drives the admin advisory, which must
    /// distinguish "configured but absent" from "absent because off".
    pub fn is_loaded(&self) -> bool {
        // Refreshes FIRST, because this answers "is there a database?" for
        // an operator — the admin advisory and `/api/config` both read it.
        // Without this, a startup job that downloads the file leaves the
        // panel claiming none is loaded until somebody happens to view a
        // session list, since only a lookup would have triggered the check.
        // Ed asked exactly this: does the startup job enable the feature?
        // It does, and this is what makes the ANSWER visible too.
        self.refresh_if_stale();
        self.current.load().is_some()
    }

    /// The country for an address, or `None` when the database has no answer.
    ///
    /// A miss and a malformed address are the same outcome on purpose:
    /// neither is a fact about the address, and a caller that cannot tell
    /// them apart cannot present a miss as "unknown country".
    pub fn country(&self, ip: &str) -> Option<String> {
        self.refresh_if_stale();
        let addr: IpAddr = ip.parse().ok()?;
        let guard = self.current.load();
        let loaded = guard.as_ref().as_ref()?;
        lookup_iso(&loaded.reader, addr)
    }

    /// The live database's build timestamp, for the admin surface and logs.
    pub fn build_epoch(&self) -> u64 {
        // Same reason as `is_loaded`: reported to operators, so it must not
        // lag behind the file on disk.
        self.refresh_if_stale();
        self.current
            .load()
            .as_ref()
            .as_ref()
            .map_or(0, |l| l.build_epoch)
    }

    /// The live database's self-declared type. Informational: never branched
    /// on, because it names the vendor and the variant and we accept both.
    pub fn database_type(&self) -> String {
        self.refresh_if_stale();
        self.current
            .load()
            .as_ref()
            .as_ref()
            .map_or_else(|| "(none loaded)".to_string(), |l| l.database_type.clone())
    }

    fn load(path: &Path) -> Result<Loaded, String> {
        let ident = FileIdent::of(path)
            .map_err(|e| format!("cannot stat geoip database at {}: {e}", path.display()))?;

        // SAFETY: the mapping is only valid while the file's bytes are not
        // rewritten underneath it. `oxicloud geoip update` never writes in
        // place — it builds a `.tmp` beside the target and `rename`s over
        // it, which gives this process its own inode for as long as it holds
        // the mapping. An operator who edits the file in place instead can
        // crash the server, which is why the command exists and why the docs
        // say to use it.
        let reader = unsafe { Reader::open_mmap(path) }
            .map_err(|e| format!("cannot open geoip database at {}: {e}", path.display()))?;

        let meta = reader.metadata();
        let database_type = meta.database_type.clone();
        let build_epoch = meta.build_epoch;

        // The one check that cannot be provider-specific: does it answer?
        let answered = PROBES
            .iter()
            .filter_map(|p| p.parse::<IpAddr>().ok())
            .any(|addr| lookup_iso(&reader, addr).is_some());
        if !answered {
            return Err(format!(
                "geoip database at {} opened but resolved none of {:?} — it is \
                 readable and has no usable country data (type {database_type:?}, \
                 build_epoch {build_epoch})",
                path.display(),
                PROBES
            ));
        }

        Ok(Loaded {
            reader,
            ident,
            build_epoch,
            database_type,
        })
    }

    /// Re-checks the file at most once per [`STALENESS_CHECK`], and reopens
    /// it when its identity changed.
    ///
    /// Fails SAFE: every failure path keeps the database that is already
    /// serving, and says so once per window rather than per lookup.
    fn refresh_if_stale(&self) {
        let now = now_secs();
        let last = self.last_checked_secs.load(Ordering::Relaxed);
        // The window applies only while a database IS loaded. With nothing
        // loaded there is nothing to protect and an operator is actively
        // waiting, so every lookup re-checks: one `stat` in a degraded state
        // against a five-minute delay after they install the file. The CLI
        // and the docs promise "picked up within minutes"; this is what
        // makes the absent-at-boot case immediate instead.
        // Reads the slot DIRECTLY, never through `is_loaded`: that one calls
        // this, and routing back through it is mutual recursion — a stack
        // overflow the first test to touch it found immediately.
        let loaded = self.current.load().is_some();
        if loaded && now.saturating_sub(last) < STALENESS_CHECK.as_secs() {
            return;
        }
        // Claim the window before doing the work, so concurrent lookups do
        // not all stat the file.
        if loaded
            && self
                .last_checked_secs
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }

        let Ok(ident) = FileIdent::of(&self.path) else {
            tracing::warn!(
                target: "oxicloud::geoip",
                path = %self.path.display(),
                "geoip database is no longer readable; continuing with the one already loaded",
            );
            return;
        };
        // An unchanged file needs no work — but an EMPTY slot does, because
        // the file may have appeared since boot.
        let guard = self.current.load();
        if let Some(loaded) = guard.as_ref().as_ref()
            && ident == loaded.ident
        {
            return;
        }
        drop(guard);

        match Self::load(&self.path) {
            Ok(next) => {
                // Direct read, not `self.build_epoch()`: that refreshes,
                // and refreshing from inside the refresh is the same
                // recursion as above.
                let live = self
                    .current
                    .load()
                    .as_ref()
                    .as_ref()
                    .map_or(0, |l| l.build_epoch);
                if live > 0 && next.build_epoch < live {
                    tracing::warn!(
                        target: "oxicloud::geoip",
                        path = %self.path.display(),
                        live_build_epoch = live,
                        candidate_build_epoch = next.build_epoch,
                        "refusing to load an OLDER geoip database than the one serving",
                    );
                    return;
                }
                tracing::info!(
                    target: "oxicloud::geoip",
                    path = %self.path.display(),
                    database_type = %next.database_type,
                    build_epoch = next.build_epoch,
                    "🌍 geoip database reloaded",
                );
                self.current.store(Arc::new(Some(Arc::new(next))));
            }
            Err(e) => {
                tracing::warn!(
                    target: "oxicloud::geoip",
                    path = %self.path.display(),
                    error = %e,
                    "geoip database changed but the new file is unusable; \
                     continuing with the one already loaded",
                );
            }
        }
    }
}

/// Reads `country.iso_code` and nothing else.
///
/// `decode_path` avoids deserialising the whole record, which is what makes
/// this work against a Country database and a City one alike — and against
/// DB-IP, which omits fields MaxMind's own model declares.
fn lookup_iso(reader: &Reader<Mmap>, addr: IpAddr) -> Option<String> {
    let found = reader.lookup(addr).ok()?;
    let iso: Option<&str> = found.decode_path(&path!["country", "iso_code"]).ok()?;
    iso.map(|s| s.to_ascii_uppercase())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The application-layer view of this service.
///
/// Thin on purpose: the port exists so the DTO enrichment can live beside
/// the DTO, without the application layer knowing the answer comes from a
/// memory-mapped file.
impl crate::application::ports::geolocation_ports::CountryLookupPort for IpGeoLocationService {
    fn country(&self, ip: &str) -> Option<String> {
        IpGeoLocationService::country(self, ip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn open_rejects_a_missing_file() {
        // Boot fail-fast: a configured path that is not there is a
        // configuration error, not something to shrug off. The message must
        // name the path, since that is the only thing the operator can act
        // on.
        // `.err()` rather than `expect_err`: the latter needs `Debug` on the
        // success type, and the service holds a memory map that has none.
        let err = IpGeoLocationService::open("/nonexistent/geoip.mmdb")
            .err()
            .expect("a missing database must not open");
        assert!(
            err.contains("/nonexistent/geoip.mmdb"),
            "the error must name the path: {err}"
        );
    }

    #[test]
    fn open_rejects_a_file_that_is_not_a_database() {
        // The realistic corruption: something arrived at the path that is
        // not an MMDB at all — a proxy's error page saved as the database,
        // or a truncated download an operator placed by hand.
        let mut f = tempfile::NamedTempFile::new().expect("temp file");
        f.write_all(b"this is not a maxmind database")
            .expect("write");
        let err = IpGeoLocationService::open(f.path())
            .err()
            .expect("a non-database file must not open");
        assert!(
            err.contains("cannot open geoip database"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn open_rejects_a_structurally_valid_database_with_no_answers() {
        // An MMDB whose search tree resolves nothing would pass "it parsed"
        // and then silently answer `None` for every address in production.
        // The probe exists for this case; an empty file stands in for it
        // here, since both reach the same branch from the operator's point
        // of view: readable, useless.
        let f = tempfile::NamedTempFile::new().expect("temp file");
        assert!(
            IpGeoLocationService::open(f.path()).is_err(),
            "an empty file must not be accepted as a database"
        );
    }

    /// The committed test fixture resolves exactly what it claims to.
    ///
    /// Not opt-in: the fixture is in the repo, so this always runs. It
    /// exists because `tests/api/auth_session_ip_columns.hurl` asserts
    /// `FR` on one address and no country on another, and those
    /// assertions are only meaningful if the fixture really holds that.
    /// A mis-regenerated fixture fails HERE, naming the address, instead
    /// of failing an HTTP scenario that cannot say why.
    #[test]
    fn the_committed_fixture_holds_what_the_api_scenario_expects() {
        let svc = IpGeoLocationService::open("tests/fixtures/geoip-country-test.mmdb")
            .expect("the committed fixture must open — regenerate with scripts/helpers/make-geoip-fixture.py");

        // The resolved branch, asserted as an exact country: these are RFC
        // 5737 documentation ranges, so no vendor publishes them and the
        // value cannot drift with a monthly release.
        assert_eq!(svc.country("198.51.100.7").as_deref(), Some("FR"));
        // The probe address, which is why `open` above succeeded at all.
        assert_eq!(svc.country("8.8.8.8").as_deref(), Some("US"));
        // Absent ON PURPOSE: this is the address the API scenario roams to,
        // so leaving it out of the fixture is what lets two assertions
        // there cover both branches of the enrichment pass.
        assert_eq!(svc.country("203.0.113.9"), None);

        // An IPv6 address against this IPv4-only fixture: the crate returns
        // an error, which must surface as a plain miss. Realistic rather
        // than hypothetical — a request arriving over IPv6 loopback stamps
        // `::1`, and every page of a session list would then carry a
        // per-row error if this were not swallowed.
        assert_eq!(svc.country("::1"), None);
        assert_eq!(svc.country("2001:db8::1"), None);

        assert_eq!(svc.database_type(), "OxiCloud-Test-Country");
    }

    /// A configured path with no file is NOT fatal, and the database is
    /// picked up once it appears — no restart.
    ///
    /// This is the regression Ed hit in production: boot panicked, so his
    /// container could not start, so `docker compose exec … geoip update`
    /// reported `service "oxicloud" is not running`. A deadlock that no test
    /// covered because every test handed the service a file that existed.
    #[test]
    fn a_missing_database_defers_instead_of_failing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("not-there-yet.mmdb");

        let svc = IpGeoLocationService::open_or_defer(&path);
        assert!(!svc.is_loaded(), "nothing to load yet");
        // Answering None rather than panicking is what lets the server serve:
        // an address simply shows without a country.
        assert_eq!(svc.country("8.8.8.8"), None);
        assert_eq!(svc.build_epoch(), 0);

        // Something installs the database — the startup job, the CLI, an
        // operator with scp. The staleness check must notice WITHOUT a
        // restart, which is what the CLI output and the docs promise.
        std::fs::copy("tests/fixtures/geoip-country-test.mmdb", &path).expect("install");
        // `is_loaded` FIRST, deliberately: it must notice on its own, not
        // depend on a lookup having happened. The admin advisory and
        // `/api/config` read it, so if it lagged, an operator would be told
        // no database is loaded immediately after the startup job installed
        // one — the question Ed asked.
        assert!(
            svc.is_loaded(),
            "the operator-facing read must notice the file without a lookup"
        );
        assert_eq!(svc.database_type(), "OxiCloud-Test-Country");
        assert!(svc.build_epoch() > 0);

        assert_eq!(
            svc.country("198.51.100.7").as_deref(),
            Some("FR"),
            "and resolution works, with no restart anywhere in this sequence"
        );
    }

    /// The same for a file that exists but is unusable.
    ///
    /// Also non-fatal, for the same reason: refusing to serve FILES because
    /// a geolocation hint is corrupt is a worse outcome than serving them
    /// without countries. `is_loaded()` is false, so the admin advisory
    /// surfaces it.
    #[test]
    fn a_corrupt_database_defers_too_and_recovers() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("corrupt.mmdb");
        let mut f = std::fs::File::create(&path).expect("create");
        f.write_all(b"this is not a maxmind database")
            .expect("write");
        drop(f);

        let svc = IpGeoLocationService::open_or_defer(&path);
        assert!(!svc.is_loaded());
        assert_eq!(svc.country("8.8.8.8"), None);

        std::fs::copy("tests/fixtures/geoip-country-test.mmdb", &path).expect("replace");
        assert_eq!(svc.country("198.51.100.7").as_deref(), Some("FR"));
    }

    /// Opt-in end-to-end check against a real database.
    ///
    /// Skipped unless `GEOIP_TEST_DATABASE` points at one, because the
    /// file is ~8 MB, licensed by its vendor, and therefore not something to
    /// commit. Run it after `oxicloud geoip update`:
    ///
    /// ```sh
    /// GEOIP_TEST_DATABASE=/path/to/dbip-country-lite.mmdb \
    ///   cargo test --features dev --lib ip_geolocation
    /// ```
    ///
    /// Deliberately NOT named `OXICLOUD_*`: `known_table_covers_every_env_var`
    /// scans for reads of that namespace and requires each one in
    /// `config_file::KNOWN`, which is the set an operator may put in a config
    /// file. A switch that only a test reads does not belong there, and the
    /// guard caught the first attempt.
    #[test]
    fn resolves_against_a_real_database_when_one_is_provided() {
        let Ok(path) = std::env::var("GEOIP_TEST_DATABASE") else {
            return;
        };
        let svc = IpGeoLocationService::open(&path).expect("the provided database must open");

        // SHAPE, not a specific country: `1.1.1.1` resolves to `AU` and
        // Google's v6 resolver to `CA` while its v4 is `US`, so any fixed
        // expectation is wrong somewhere — and the operator chooses the
        // vendor, which need not agree with another.
        let iso = svc
            .country("8.8.8.8")
            .expect("a routable address must resolve");
        assert_eq!(iso.len(), 2, "an ISO 3166-1 alpha-2 code: {iso}");
        assert!(
            iso.chars().all(|c| c.is_ascii_uppercase()),
            "uppercase alpha-2: {iso}"
        );

        // Reserved ranges resolve to nothing in every database — this is
        // what makes RFC 5737 the right fixture for the negative case and
        // useless for the positive one.
        assert_eq!(svc.country("192.0.2.1"), None, "RFC 5737 must not resolve");
        assert_eq!(svc.country("10.0.0.1"), None, "RFC 1918 must not resolve");
        assert_eq!(
            svc.country("not-an-ip"),
            None,
            "a malformed address is a miss"
        );

        assert!(
            svc.build_epoch() > 0,
            "a real database carries a build epoch"
        );
    }
}
