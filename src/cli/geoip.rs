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

use std::path::PathBuf;

use clap::Subcommand;

use crate::infrastructure::services::geoip_update_service as svc;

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
    let path = svc::target_path(path)?;

    // The month check is the JOB's optimisation, not the operator's: someone
    // typing this command wants the file fetched, and silently doing nothing
    // because "you already have December" would be surprising at a prompt.
    // `--max-age-days` is the explicit way to ask for the skip.
    match svc::run(&path, url, max_age_days, false, chrono::Utc::now()).await? {
        svc::Outcome::Installed(installed) => {
            println!(
                "installed {} ({} bytes, type {}, built {})",
                path.display(),
                installed.bytes,
                installed.database_type,
                svc::format_epoch(installed.build_epoch),
            );
            if installed.kept_previous {
                println!(
                    "previous generation kept at {}",
                    svc::with_suffix(&path, "old").display()
                );
            }
            println!("the running server picks this up within ~5 minutes; no restart needed");
        }
        svc::Outcome::Skipped(_) => {
            println!(
                "{} was built {} and is within the requested window — nothing to do",
                path.display(),
                svc::format_epoch(
                    svc::holds_current_release(&path, chrono::Utc::now()).unwrap_or(0)
                ),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_path_and_no_env_is_an_error_naming_both_ways_in() {
        // The only logic left in this module is argument plumbing; the
        // download, the swap and the month arithmetic are pinned in
        // `geoip_update_service`, where both callers share them.
        let err = svc::target_path(None)
            .err()
            .filter(|_| std::env::var("OXICLOUD_GEOIP_DATABASE_PATH").is_err());
        if let Some(message) = err {
            assert!(message.contains("--path"), "{message}");
            assert!(
                message.contains("OXICLOUD_GEOIP_DATABASE_PATH"),
                "{message}"
            );
        }
    }

    #[test]
    fn an_explicit_path_wins_over_the_environment() {
        let chosen = svc::target_path(Some(PathBuf::from("/tmp/explicit.mmdb")))
            .expect("an explicit path always resolves");
        assert_eq!(chosen, PathBuf::from("/tmp/explicit.mmdb"));
    }
}
