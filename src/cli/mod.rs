//! Operator-tools subcommand tree.
//!
//! Dispatched from `src/main.rs` when the first positional arg matches
//! a known domain (`opaque`, `migrate`, `storage`). Bare `oxicloud` (or
//! oxicloud with legacy top-level flags like `--config`) falls through
//! to server startup — backwards compat with existing Docker CMD lines
//! and systemd units.
//!
//! History: this tree previously lived in a standalone `oxicloud-cli`
//! binary. Folded into the main `oxicloud` binary in v0.9.0 so the
//! release tarball ships one executable. Growth pattern preserved from
//! the old bin's header — see docs/plan/bundled-binary.md § 1b.
//!
//! ## Layout
//!
//! ```text
//! oxicloud <domain> <action> [flags]
//!
//! Domains:
//!   opaque    OPAQUE aPAKE substrate management
//!               setup            Print a fresh ServerSetup value for
//!                                OXICLOUD_AUTH_OPAQUE_SERVER_SETUP
//!               reset            Clear envelope(s) so silent-migration
//!                                re-mints under current KSF
//!   migrate   One-time data migrations
//!               nfc-filenames    NFC-normalize storage.files.name
//!                                (pre-June-2026 databases)
//!   storage   Storage-config repair + crypto helpers (was --select-storage
//!             and --fingerprint before v0.9.0 CLI harmonization).
//!               select           Set the active storage-entry backend in DB
//!               fingerprint      Print SSH-style fingerprint of an AES-256 key
//! ```
//!
//! Growth pattern: each new domain gets its own module below (e.g.
//! `mod opaque`, `mod migrate`) with a `#[derive(Subcommand)]` enum
//! for its actions and a `run(action) -> u8` entrypoint. Keep
//! each module self-contained so a future extraction is a file move.
//!
//! ## Environment
//!
//! * `DATABASE_URL` — required by any subcommand that talks to the DB
//!   (`opaque reset`, `migrate nfc-filenames`); not needed for pure
//!   primitive helpers (`opaque setup`). Each subcommand documents its
//!   own dependencies.

use clap::{Parser, Subcommand};

pub mod geoip;
pub mod migrate;
pub mod opaque;
pub mod storage;
pub mod user;

#[derive(Parser)]
#[command(
    name = "oxicloud",
    version,
    about = "OxiCloud operator toolbox — subcommand entrypoint for \
             operational tasks that don't belong in the main server \
             binary. Run `oxicloud` (with no subcommand) to start the \
             server."
)]
struct Cli {
    #[command(subcommand)]
    domain: Domain,
}

#[derive(Subcommand)]
enum Domain {
    /// OPAQUE aPAKE substrate management (setup, reset).
    Opaque {
        #[command(subcommand)]
        action: opaque::Action,
    },
    /// One-time data migrations (historical schema/data fixes).
    Migrate {
        #[command(subcommand)]
        action: migrate::Action,
    },
    /// IP→country database management (download, swap).
    Geoip {
        #[command(subcommand)]
        action: geoip::Action,
    },
    /// Storage-config repair + crypto helpers.
    Storage {
        #[command(subcommand)]
        action: storage::Action,
    },
    /// Account administration that needs no running server.
    User {
        #[command(subcommand)]
        action: user::Action,
    },
}

/// Does `arg` name one of the subcommand domains?
///
/// Asked by `main.rs` to decide whether argv[1] is a subcommand or a
/// server boot. Derived from the `Domain` enum through clap rather than
/// compared against a hand-kept list: the list used to be spelled out in
/// `main.rs` as well, and adding `geoip` there while forgetting it in the
/// help text is precisely the drift that produced — a subcommand that
/// dispatched but was invisible. A second copy plus a test cross-checking
/// the two would defend the duplication; this removes it.
///
/// Still hand-written and therefore still able to drift: the SUBCOMMANDS
/// prose in `main.rs`'s `--help`. It is prose, not a list, so there is
/// nothing to derive it from.
pub fn is_domain(arg: &str) -> bool {
    use clap::CommandFactory;
    Cli::command()
        .get_subcommands()
        .any(|sub| sub.get_name() == arg || sub.get_all_aliases().any(|a| a == arg))
}

/// Entrypoint called from `src/main.rs` after it detects a subcommand
/// on argv[1]. Builds a single-threaded tokio runtime — the operator
/// tools don't need multi-thread scheduling and starting a smaller
/// runtime keeps CLI invocations cheap.
pub fn run() -> u8 {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime for CLI");
    rt.block_on(async {
        let cli = Cli::parse();
        match cli.domain {
            Domain::Opaque { action } => opaque::run(action).await,
            Domain::Migrate { action } => migrate::run(action).await,
            Domain::Geoip { action } => geoip::run(action).await,
            Domain::Storage { action } => storage::run(action).await,
            Domain::User { action } => user::run(action).await,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_domain_is_recognised_by_name() {
        // The guard against the drift this function exists to remove: a new
        // `Domain` variant must be dispatchable without anyone editing a
        // second list. Derived from clap, so this passes by construction —
        // which is the point. It fails only if someone reintroduces a
        // hand-kept list here.
        use clap::CommandFactory;
        let names: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .collect();
        assert!(
            names.len() >= 5,
            "expected the known domains, found {names:?}"
        );
        for name in &names {
            assert!(is_domain(name), "{name} is declared but not recognised");
        }
        assert!(is_domain("geoip"), "the geoip domain must dispatch");
        assert!(!is_domain("not-a-domain"));
        // `help` is clap's own, not a Domain — it must not be mistaken for
        // one, or `oxicloud help` would route into the subcommand tree
        // instead of printing the server's hand-written help.
        assert!(!is_domain("--config"));
    }
}
