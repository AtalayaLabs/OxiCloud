//! `geoip` subcommand domain — fetching the IP→country database.
//!
//! One action: `update`. Design and rationale in
//! `docs/plan/ip-geolocation.md` § Who downloads it.
//!
//! **Why a subcommand and not a shell script.** A script is a second
//! artefact to install beside the server and keep in step with it; the
//! subcommand ships inside the binary that reads the file, which is also
//! why it can verify with the server's own code — see below.
//!
//! **Why not a background job.** OxiCloud does not decide when the
//! operator's data is refreshed. Someone running MaxMind's `geoipupdate`
//! on their own schedule, or mirroring internally, must not have a second
//! downloader fighting them. So this runs when invoked — from cron, from a
//! systemd timer, or by hand — and never on its own.
//!
//! The one integrity check that matters is **opening the file with
//! `IpGeoLocationService`**, the same type the server opens it with at
//! boot. A separate check here could pass while boot fails; this one
//! cannot. DB-IP publishes checksums only inside an HTML page, over the
//! uncompressed file, and every sibling-URL convention for a `.sum`
//! or `.sha256` 404s — so there is no digest to fetch even if we wanted
//! one, which `docs/plan/ip-geolocation.md` § Checksums records.

use std::path::{Path, PathBuf};

use clap::Subcommand;

use crate::infrastructure::services::ip_geolocation_service::IpGeoLocationService;

/// DB-IP publishes one file per calendar month, named for that month.
const DBIP_URL_TEMPLATE: &str = "https://download.db-ip.com/free/dbip-country-lite-{month}.mmdb.gz";

/// Refuse a response that is implausibly small or large before unpacking
/// it. The December 2026 file is 4.2 MB gzipped; the bounds are wide
/// enough to survive years of growth and tight enough to reject an error
/// page or a redirect body saved as a database.
const MIN_COMPRESSED_BYTES: u64 = 512 * 1024;
const MAX_COMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Subcommand)]
pub enum Action {
    /// Download a fresh IP→country database and swap it in.
    Update {
        /// Where to write it. Defaults to `OXICLOUD_GEOIP_DATABASE_PATH`.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Fetch from here instead of DB-IP. For an internal mirror, or a
        /// MaxMind file an operator's licence lets them download — the
        /// reader is vendor-neutral, so anything GeoIP2-shaped works.
        /// A `.gz` URL is unpacked; anything else is written as-is.
        #[arg(long)]
        url: Option<String>,
        /// Do nothing if the database already in place was built within this
        /// many days. Exits 0 without fetching.
        ///
        /// For a container that runs this at START as well as on a timer: a
        /// restart loop would otherwise re-download several megabytes every
        /// time, and the data only changes monthly. Measured from the file's
        /// own build date, not its mtime, so re-fetching the same month's
        /// release does not make it look fresh.
        #[arg(long, value_name = "DAYS")]
        max_age_days: Option<u32>,
    },
}

pub async fn run(action: Action) -> u8 {
    match action {
        Action::Update {
            path,
            url,
            max_age_days,
        } => match update(path, url, max_age_days).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("geoip update failed: {e}");
                1
            }
        },
    }
}

async fn update(
    path: Option<PathBuf>,
    url: Option<String>,
    max_age_days: Option<u32>,
) -> Result<(), String> {
    let path = match path.or_else(|| {
        std::env::var("OXICLOUD_GEOIP_DATABASE_PATH")
            .ok()
            .map(PathBuf::from)
    }) {
        Some(p) => p,
        None => {
            return Err(
                "no target path: pass --path, or set OXICLOUD_GEOIP_DATABASE_PATH (the server \
                 reads the same variable, so setting it is what enables the feature)"
                    .to_string(),
            );
        }
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }

    // Fresh enough? Then do no network work at all. Checked by OPENING the
    // existing file, so a corrupt one is treated as absent and replaced
    // rather than trusted for its age.
    if let Some(days) = max_age_days.filter(|d| *d > 0) {
        if let Ok(current) = IpGeoLocationService::open(&path) {
            let built = current.build_epoch() as i64;
            let age_secs = chrono::Utc::now().timestamp() - built;
            if built > 0 && age_secs < i64::from(days) * 24 * 60 * 60 {
                println!(
                    "{} was built {} and is within {days} days — nothing to do",
                    path.display(),
                    format_epoch(current.build_epoch()),
                );
                return Ok(());
            }
        }
    }

    // `.tmp` BESIDE the target, never in /tmp: the swap below is a
    // `rename`, which is only atomic within one filesystem.
    let tmp = with_suffix(&path, "tmp");
    let previous = with_suffix(&path, "old");

    let (source, explicit) = match url {
        Some(u) => (u, true),
        None => (dbip_url(&current_month()), false),
    };

    println!("fetching {source}");
    let fetched = match download(&source, &tmp).await {
        Ok(n) => n,
        Err(e) if !explicit => {
            // A new month's file does not exist until DB-IP publishes it,
            // so the first days of a month 404 on the current name. Fall
            // back rather than fail: a cron job must not start erroring
            // on the 1st of every month.
            let fallback = dbip_url(&previous_month());
            println!("  {e}\n  falling back to {fallback}");
            download(&fallback, &tmp).await?
        }
        Err(e) => return Err(e),
    };

    // Verified by the SERVER's own reader, which is the whole point: this
    // either opens and answers a probe, or the file is not usable and
    // nothing is swapped in. `.tmp` is left for inspection on failure.
    let candidate = IpGeoLocationService::open(&tmp)
        .map_err(|e| format!("downloaded {fetched} bytes to {} but it is not usable: {e}\n  left in place for inspection", tmp.display()))?;
    let build = candidate.build_epoch();
    let kind = candidate.database_type();
    drop(candidate);

    // Keep one previous generation, and never leave the path ABSENT: hard
    // link the current file aside, then `rename` over it. A reader that
    // has the old file mapped keeps its inode either way, which is what
    // makes the swap safe under a running server.
    if path.exists() {
        let _ = std::fs::remove_file(&previous);
        std::fs::hard_link(&path, &previous)
            .map_err(|e| format!("cannot keep a copy at {}: {e}", previous.display()))?;
    }
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("cannot move {} into place: {e}", tmp.display()))?;

    println!(
        "installed {} ({} bytes, type {kind}, built {})",
        path.display(),
        fetched,
        format_epoch(build),
    );
    if previous.exists() {
        println!("previous generation kept at {}", previous.display());
    }
    println!("the running server picks this up within ~5 minutes; no restart needed");
    Ok(())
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
/// Appends rather than replacing, so the target's own extension survives
/// and `foo.mmdb.old` cannot collide with a differently-named database in
/// the same directory.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".");
    s.push(suffix);
    PathBuf::from(s)
}

fn dbip_url(month: &str) -> String {
    DBIP_URL_TEMPLATE.replace("{month}", month)
}

fn current_month() -> String {
    chrono::Utc::now().format("%Y-%m").to_string()
}

fn previous_month() -> String {
    // Via the trait, since `Datelike`'s accessors are not inherent.
    use chrono::Datelike;
    let now = chrono::Utc::now();
    month_before(now.year(), now.month())
}

/// Split from the clock so the January case is testable: reading
/// `Utc::now()` means a test only ever exercises whichever rollback this
/// month happens to be.
fn month_before(year: i32, month: u32) -> String {
    let (y, m) = if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    };
    format!("{y:04}-{m:02}")
}

fn format_epoch(epoch: u64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| format!("epoch {epoch}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_suffix_is_appended_so_the_target_extension_survives() {
        // `set_extension` would turn `dbip.mmdb` into `dbip.tmp`, which
        // then collides with the `.tmp` of any other database in the same
        // directory — and leaves a stray file that no longer looks related
        // to its target.
        assert_eq!(
            with_suffix(Path::new("/var/lib/oxicloud/dbip.mmdb"), "tmp"),
            PathBuf::from("/var/lib/oxicloud/dbip.mmdb.tmp")
        );
        assert_eq!(with_suffix(Path::new("db"), "old"), PathBuf::from("db.old"));
    }

    #[test]
    fn the_month_rolls_back_over_a_year_boundary() {
        // The fallback exists because a new month's file does not exist
        // until DB-IP publishes it, so a cron job hits a 404 on the 1st.
        // January must ask for the PREVIOUS December: the naive `m - 1`
        // gives `2027-00`, which would 404 every January — a bug that
        // appears once a year and is invisible the rest of the time,
        // which is exactly why this is pinned rather than eyeballed.
        assert_eq!(month_before(2027, 1), "2026-12");
        assert_eq!(month_before(2026, 12), "2026-11");
        assert_eq!(month_before(2026, 3), "2026-02");
        // Zero-padded, since the URL carries the month literally.
        assert_eq!(month_before(2026, 10), "2026-09");
    }

    #[test]
    fn the_live_clock_feeds_the_same_function() {
        // Guards the wiring rather than the arithmetic: a `previous_month`
        // that stopped calling `month_before` would make every pin above
        // vacuous.
        let month = previous_month();
        let (y, m) = month.split_once('-').expect("YYYY-MM");
        assert_eq!(y.len(), 4, "{month}");
        assert!(
            (1..=12).contains(&m.parse::<u32>().expect("numeric")),
            "{month}"
        );
    }

    #[test]
    fn the_url_names_the_month() {
        assert_eq!(
            dbip_url("2026-12"),
            "https://download.db-ip.com/free/dbip-country-lite-2026-12.mmdb.gz"
        );
    }
}
