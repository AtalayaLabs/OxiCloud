#![allow(async_fn_in_trait)]

// mimalloc returns freed pages to the OS only when `MIMALLOC_PURGE_DELAY` is
// low/zero. With the default it retains them, so process RSS clamps at the peak
// even after the in-memory caches (file content, thumbnails, transcode) expire
// by TTL. The Dockerfile and docker-compose set `MIMALLOC_PURGE_DELAY=0` so RSS
// tracks the live working set — benchmarked on musl/aarch64 at ~400 MB
// reclaimed after a 400 MB alloc→free spike, vs 0 MB by default, at no
// throughput cost. (jemalloc with `muzzy_decay_ms:0` is an equivalent
// alternative; mimalloc+env is preferred on the musl/Alpine target — its
// `background_thread` is unsupported there.)
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::net::SocketAddr;
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, TcpKeepalive, Type};

use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use oxicloud::application_host::Application;
/// OxiCloud - Cloud Storage Platform
///
/// OxiCloud is a NextCloud-like file storage system built in Rust with a focus on
/// performance, security, and clean architecture. The system provides:
///
/// - File and folder management with rich metadata
/// - User authentication and authorization
/// - File trash system with automatic cleanup
/// - Efficient handling of large files through parallel processing
/// - Compression capabilities for bandwidth optimization
/// - RESTful API and web interface
///
/// The architecture follows the Clean/Hexagonal Architecture pattern with:
///
/// - Domain Layer: Core business entities and repository interfaces (domain/*)
/// - Application Layer: Use cases and service orchestration (application/*)
/// - Infrastructure Layer: Technical implementations of repositories (infrastructure/*)
/// - Interface Layer: API endpoints and web controllers (interfaces/*)
///
/// Dependencies are managed through dependency inversion, with high-level modules
/// defining interfaces (ports) that low-level modules implement (adapters).
///
/// @author OxiCloud Development Team
use oxicloud::common;

fn parse_addr(host: &str, port: u16) -> Result<SocketAddr, String> {
    // Strip surrounding brackets from IPv6: [::1] -> ::1
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);

    // Try parsing as IPv6 first, then IPv4
    // and format the address string accordingly
    //   - IPv6: "[::1]:8080"
    //   - IPv4: "127.0.0.1:8080"
    let addr_str = if host.contains(':') {
        format!("[{host}]:{port}") // IPv6
    } else {
        format!("{host}:{port}") // IPv4
    };

    addr_str
        .parse::<SocketAddr>()
        .map_err(|e| format!("Invalid address '{}': {}", addr_str, e))
}

fn make_socket(addr: &SocketAddr, reuse_port: bool) -> std::io::Result<Socket> {
    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    // SO_REUSEPORT: opt-in only — must be explicitly enabled via
    // OXICLOUD_REUSE_PORT=true.  Disabled by default so that accidentally
    // starting a second instance fails fast with "address already in use"
    // rather than silently sharing the port.
    #[cfg(not(windows))]
    if reuse_port {
        socket.set_reuse_port(true)?;
    }
    // Disable Nagle's algorithm — send small responses (JSON, PROPFIND)
    // immediately instead of waiting up to 40ms for coalescing.
    socket.set_tcp_nodelay(true)?;
    // Detect dead connections within 60s instead of hours
    socket.set_keepalive(true)?;
    socket.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(60))
            .with_interval(Duration::from_secs(10)),
    )?;
    socket.set_nonblocking(true)?;

    // For IPv6: disable dual-stack to be explicit about what you're binding
    // (set true to restrict to IPv6-only, false to also accept IPv4-mapped)
    if addr.is_ipv6() {
        socket.set_only_v6(true)?; // explicit: one socket = one protocol
    }

    socket.bind(&(*addr).into())?;
    // High backlog for connection bursts (WebDAV clients open many parallel connections)
    socket.listen(2048)?;

    Ok(socket)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // ── Operator subcommand dispatch ─────────────────────────────────
    //
    // If argv[1] matches a known subcommand domain, hand off to the
    // clap-driven CLI tree in `src/cli/` and exit with its ExitCode.
    // Bare `oxicloud` (or oxicloud with legacy top-level flags below)
    // falls through to the server startup path — backwards compat with
    // every existing Docker CMD line, systemd unit, and docker-compose
    // entry that just runs `oxicloud` with no args.
    //
    // Absorbed here from the standalone `oxicloud-cli` +
    // `migrate-nfc-filenames` binaries in v0.9.0 so the release tarball
    // ships one executable. See docs/plan/bundled-binary.md § 1b.
    if let Some(first) = std::env::args().nth(1)
        && oxicloud::cli::is_domain(&first)
    {
        // Load `.env` from CWD before dispatching so subcommands see the
        // same `DATABASE_URL` / `OXICLOUD_*` variables the server-startup
        // path does. Without this, `oxicloud migrate nfc-filenames`
        // errors out with `DATABASE_URL not set` for any operator who
        // keeps their config in `.env` (i.e. every self-host on a
        // homelab, per the standard project layout).
        //
        // A live shell export still wins over either source, as on the
        // server path. `--config <path>` is not available here — the flag
        // is parsed after this dispatch — so a subcommand takes its pinned
        // config from `OXICLOUD_CONFIG`, which needs no argv parsing.
        match std::env::var("OXICLOUD_CONFIG")
            .ok()
            .filter(|p| !p.is_empty())
        {
            Some(path) => {
                if let Err(e) = load_config_file(&path) {
                    eprintln!("failed to load config {path}: {e}");
                    std::process::exit(2);
                }
            }
            None => {
                dotenvy::dotenv().ok();
            }
        }

        // `oxicloud::cli::run()` returns a plain `u8` exit-code, which
        // widens exactly into `i32` for `std::process::exit`. Values are
        // 0/1/2 today; the widening is loss-free by construction.
        std::process::exit(i32::from(oxicloud::cli::run()));
    }

    // ── Legacy top-level flags (server-startup path) ─────────────────
    //
    // Minimal CLI:
    //   --version                   Print version + branch + commit hash and exit.
    //   --config <path>             Load env from this file. When given, the default
    //                               `./.env` probe is INTENTIONALLY skipped — tests
    //                               use this to isolate from a developer's repo-root
    //                               `.env`, and operators get a reproducible "this
    //                               file and nothing else" boot.
    //
    // NB: `--select-storage <name>` and `--fingerprint <key>` moved to
    // subcommands in v0.9.0 as `oxicloud storage select <name>` and
    // `oxicloud storage fingerprint <key>` respectively — dispatched
    // above via the `matches!` guard. See docs/plan/bundled-binary.md § 1c.
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!(
                    "OxiCloud v{} (branch={} commit={})",
                    env!("OXICLOUD_VERSION"),
                    env!("GIT_BRANCH"),
                    env!("GIT_HASH"),
                );
                return Ok(());
            }
            "--config" => {
                let Some(p) = args.next() else {
                    eprintln!("--config requires a path argument");
                    std::process::exit(2);
                };
                config_path = Some(p);
            }
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            other => {
                eprintln!("Unknown argument: {other}");
                eprintln!("Try `oxicloud --help`.");
                std::process::exit(2);
            }
        }
    }

    // `OXICLOUD_CONFIG` is the flag's environment equivalent — systemd units
    // and container images set variables far more easily than argv.
    let config_path = config_path.or_else(|| {
        std::env::var("OXICLOUD_CONFIG")
            .ok()
            .filter(|p| !p.is_empty())
    });

    match config_path {
        Some(ref path) => {
            // Explicit file → hard error on a missing/unreadable path.
            // Silent fallback would defeat the purpose of pinning the
            // config source.
            if let Err(e) = load_config_file(path) {
                eprintln!("failed to load config {path}: {e}");
                std::process::exit(2);
            }
        }
        None => {
            // Default dev-convenience probe at CWD/.env.
            dotenvy::dotenv().ok();
        }
    }

    // Tracing first: `AppConfig::from_env()` warns about several
    // misconfigurations, and those lines are only emitted once a
    // subscriber is installed.
    init_tracing();

    // The config is loaded here, before the runtime exists, because the
    // runtime is sized from it.
    let config = common::config::AppConfig::from_env();
    let runtime = build_runtime(&config.runtime)?;

    runtime.block_on(run(config))
}

/// Load a pinned config file: TOML by extension, otherwise a `.env`.
///
/// Neither overrides the surrounding environment — defaults < file <
/// environment, the order operators expect from a mounted config file plus
/// `-e` overrides. This is a change for `--config <file>.env`, which used to
/// win over the process environment; the default `./.env` probe already
/// yielded to it.
fn load_config_file(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let path = std::path::Path::new(path);
    if common::config_file::is_toml_path(path) {
        let applied = common::config_file::apply(path)?;
        // Too early for tracing — the subscriber is installed a few lines
        // later, once the config it might configure has been read.
        eprintln!(
            "loaded {} settings from {}{}",
            applied.set,
            path.display(),
            match applied.overridden {
                0 => String::new(),
                n => format!(" ({n} overridden by the environment)"),
            }
        );
    } else {
        dotenvy::from_filename(path)?;
    }
    Ok(())
}

/// Print the `--help` output. Kept as a fn (not an inline string) so
/// the layout is easy to eyeball + doesn't clutter the argv match arm.
///
/// One `println!` per output line — source layout matches what the
/// user sees. Longer than one big raw string but grep-friendly (a
/// specific flag description shows up as its own hit) and diffs stay
/// line-local.
///
/// Sections: USAGE (invocation shapes) → OPTIONS (per-flag
/// explanations) → ENVIRONMENT (the small set of env vars an operator
/// checks at first boot). Everything else lives in `example.env` —
/// listing all 80+ env knobs here would rot every release.
fn print_help() {
    println!(
        "OxiCloud v{} (branch={} commit={})",
        env!("OXICLOUD_VERSION"),
        env!("GIT_BRANCH"),
        env!("GIT_HASH"),
    );
    println!();
    println!("USAGE:");
    println!("  oxicloud [--config <path>]              Boot the server. This is the normal");
    println!("                                          invocation for a docker/systemd unit.");
    println!("                                          <path> is a TOML config file (.toml) or");
    println!("                                          a .env file; OXICLOUD_CONFIG=<path> does");
    println!("                                          the same and is honoured by subcommands.");
    println!();
    println!("  oxicloud <subcommand> [args...]         Operator toolbox — one-shot tools that");
    println!("                                          exit after completing (see SUBCOMMANDS).");
    println!();
    println!("  oxicloud --version                      Print version + commit and exit.");
    println!();
    println!("  oxicloud --help                         Print this help and exit.");
    println!();
    println!();
    println!("SUBCOMMANDS:");
    println!("  opaque <action>       OPAQUE aPAKE substrate management.");
    println!("      setup             Print a fresh ServerSetup (persist as");
    println!("                        OXICLOUD_AUTH_OPAQUE_SERVER_SETUP). Runs once per");
    println!("                        deployment. Rotating invalidates every user's envelope.");
    println!("      reset             Clear envelope(s) so silent-migration re-mints under");
    println!("                        the current KSF. Use after KSF rotation. Flags:");
    println!("                        --user <email|username> | --all, plus --dry-run.");
    println!();
    println!("  migrate <action>      One-time data migrations (historical schema/data fixes).");
    println!("      nfc-filenames     NFC-normalize storage.files.name across the instance.");
    println!("                        Cleanup for databases populated before the June 2026");
    println!("                        write-time fix; new installs never need it. Flag:");
    println!("                        --dry-run to preview without writing.");
    println!();
    println!("  geoip <action>        IP\u{2192}country database management.");
    println!("      update            Download a fresh database, verify it by OPENING it");
    println!("                        with the server's own reader, and swap it in");
    println!("                        atomically \u{2014} keeping one previous generation as");
    println!("                        <path>.old. A running server picks the new file up");
    println!("                        within ~5 minutes; no restart. A bad download");
    println!("                        leaves the working database untouched. Defaults to");
    println!("                        DB-IP Lite (CC BY 4.0) and to");
    println!("                        OXICLOUD_GEOIP_DATABASE_PATH; --url takes a mirror");
    println!("                        or a MaxMind file, --path a one-off target. Run it");
    println!("                        from cron \u{2014} OxiCloud never downloads on its own.");
    println!();
    println!("  storage <action>      Storage-config repair + crypto helpers.");
    println!("      select <name>     Set the active storage-entry backend and exit. Use to");
    println!("                        unblock boot after renaming/removing an entry in `.env`");
    println!("                        while the DB still points at the old name. Was");
    println!("                        `--select-storage <name>` before v0.9.0.");
    println!("      fingerprint <k|-> Print the SSH-style colon-hex fingerprint of a base64");
    println!("                        AES-256 key. Same shape as the v1 blob header's");
    println!("                        <key_fp> field and the `backend_rotate` completion");
    println!("                        summary. Read stdin with `-` to keep keys out of shell");
    println!("                        history. Was `--fingerprint <k|->` before v0.9.0.");
    println!();
    println!("  user <action>         Account administration (no running server needed).");
    println!("      promote-to-owner  Designate the server owner — the account other admins");
    println!("                        cannot demote, deactivate, delete, or take over via a");
    println!("                        password reset. For installs UPGRADED from before the");
    println!("                        Owner role; fresh installs get one at setup. Refuses if");
    println!("                        an owner already exists (transfer instead). Args:");
    println!("                        <email|username>, plus --dry-run.");
    println!();
    println!("  Each subcommand has its own `--help`, e.g. `oxicloud opaque reset --help`.");
    println!("  Subcommands require the same env vars as the server (DATABASE_URL etc.).");
    println!();
    println!();
    println!("OPTIONS:");
    println!("  --config <path>");
    println!("      Load environment variables from <path> instead of the default `./.env`.");
    println!("      When set, the file WINS over any pre-existing shell exports (the");
    println!("      overriding variant of dotenvy). Use for reproducible CI / systemd");
    println!("      unit boots where a leaked shell export must not silently corrupt");
    println!("      config. Without this flag, the default `./.env` probe is");
    println!("      non-overriding — shell exports win — matching dev convenience.");
    println!();
    println!("  --version, -V");
    println!("      Print the version, git branch, and commit hash. Exits 0.");
    println!();
    println!("  --help, -h");
    println!("      Print this help. Exits 0.");
    println!();
    println!();
    println!("ENVIRONMENT:");
    println!("  DATABASE_URL          PostgreSQL connection string (required for boot and");
    println!("                        for `storage select`).");
    println!();
    println!("  OXICLOUD_SERVER_HOST  Bind host (default: 127.0.0.1).");
    println!("  OXICLOUD_SERVER_PORT  Bind port (default: 8086).");
    println!();
    println!("  OXICLOUD_STORAGE_ENTRIES=<n1>,<n2>,...");
    println!("                        Comma-separated list of named storage entries. Each");
    println!("                        entry N declared here reads its config from");
    println!("                        `OXICLOUD_STORAGE_<N>_BACKEND`,");
    println!("                        `OXICLOUD_STORAGE_<N>_S3_BUCKET`, etc. See");
    println!("                        `docs/plan/storage-multi-entry.md` for the full");
    println!("                        contract. When unset (with legacy flat storage");
    println!("                        vars present) one entry named `default` is");
    println!("                        synthesised.");
    println!();
    println!("The full env-var surface is documented in `example.env` at the repo root.");
}

/// Install the tracing subscriber.
fn init_tracing() {
    // Initialize tracing.
    //
    // Default access-log policy — two independent directives are
    // injected unless the operator has already named them:
    //
    //   `http=warn`         (4xx + 5xx for every access-log target)
    //   `http::web=error`   (5xx only for static / ServeDir / catch-all)
    //
    // `http::web` is pulled down to ERROR because it's the noisiest
    // surface (every CSS/JS/img/favicon request hits it) and its
    // 4xx are almost always "browser asked for a file we don't ship",
    // not a real signal. Operators investigating a 404 storm can
    // promote it back: `RUST_LOG=info,http::web=warn`.
    //
    // The detection is substring-based:
    //   - `http=` in RUST_LOG  → operator owns the http baseline.
    //   - `http::web=` in RUST_LOG → operator owns the web subtarget.
    // The two are independent — supplying `http=info` still gets a
    // free `http::web=error` unless the operator named that too.
    //
    // Empty / unset / no http directives → both defaults applied.
    // Note that `http::web=…` does NOT contain `http=` as a substring
    // (different characters around the `:`), so the two checks don't
    // alias each other.
    let rust_log = match std::env::var("RUST_LOG").ok().filter(|s| !s.is_empty()) {
        None => "info,http=warn,http::web=error".to_string(),
        Some(mut s) => {
            if !s.contains("http=") {
                s.push_str(",http=warn");
            }
            if !s.contains("http::web=") {
                s.push_str(",http::web=error");
            }
            s
        }
    };
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(rust_log))
        .with(tracing_subscriber::fmt::layer())
        .init();
}

/// Construct the multi-threaded Tokio runtime with explicit, CFS-quota-aware
/// pool sizes.
///
/// `#[tokio::main]` hides two defaults that misbehave under container limits:
///   • worker threads default to `available_parallelism()`, which honours CPU
///     affinity but **ignores the CFS quota** (`--cpus` / `cpu.max`) — so on a
///     2-core-quota container on a 64-core host it spawns 64 workers that
///     time-slice across 2 cores.
///   • the blocking pool defaults to a flat **512** threads — a multi-GB RSS
///     blast radius for this heavy `spawn_blocking` user.
///
/// Both come from [`common::runtime::pool_sizes`], filled from the config
/// (env-overridable via
/// `OXICLOUD_WORKER_THREADS` / `OXICLOUD_MAX_BLOCKING_THREADS`). Unset env on an
/// uncontended host reproduces the previous behaviour.
fn build_runtime(cfg: &common::config::RuntimeConfig) -> std::io::Result<tokio::runtime::Runtime> {
    let (workers, max_blocking) = common::runtime::pool_sizes(cfg);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(max_blocking)
        .thread_name("oxicloud-worker")
        .enable_all()
        .build()
}

/// Async entrypoint, driven by the runtime built in [`main`].
async fn run(config: common::config::AppConfig) -> Result<(), Box<dyn std::error::Error>> {
    oxicloud::interfaces::middleware::trusted_proxy::log_config();

    tracing::info!(
        "OxiCloud v{} | branch={} commit={}",
        env!("OXICLOUD_VERSION"),
        env!("GIT_BRANCH"),
        env!("GIT_HASH")
    );

    // Surface the runtime pool sizing `build_runtime` chose. It resolves the
    // same `RuntimeConfig` from the environment before the runtime exists;
    // reading it back off `config` here keeps one source of truth. `available`
    // is what tokio's default would have used; `cgroup_cpu_quota` is the CFS
    // limit it ignores. When the two diverge, the worker count tracks the
    // smaller (effective) value — the whole point of the explicit builder.
    let (rt_workers, rt_max_blocking) = common::runtime::pool_sizes(&config.runtime);
    tracing::info!(
        worker_threads = rt_workers,
        max_blocking_threads = rt_max_blocking,
        available_parallelism =
            std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        cgroup_cpu_quota = ?common::runtime::cgroup_cpu_quota(),
        "Tokio runtime pools sized"
    );

    let application = Application::build(config.clone())
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e })?;
    // Start server — tuned socket for low-latency responses
    // TODO: suport multiple addresses ?
    let addr = parse_addr(&config.server_host, config.server_port)?;

    // SO_REUSEPORT: disabled by default — a second instance on the same port
    // fails loudly instead of silently sharing the socket.  Set
    // OXICLOUD_REUSE_PORT=true only when you deliberately run multiple
    // workers (e.g. behind a process supervisor or during a rolling restart).
    let reuse_port = config.reuse_port;

    if reuse_port {
        tracing::warn!(
            "OXICLOUD_REUSE_PORT is enabled — multiple processes may bind to port {}",
            config.server_port
        );
    }

    tracing::info!("Starting OxiCloud server on http://{}", addr);

    // Opt-in Prometheus `/metrics` exporter on a separate listener.
    // Installs the recorder BEFORE the main listener starts serving so
    // the first request's counter increments are captured (recorder
    // install is racy vs first emit — order matters).
    if let Some(metrics_addr) = config.metrics_listen
        && let Err(err) = oxicloud::interfaces::metrics::spawn(metrics_addr).await
    {
        // Fail loudly: operators asked for metrics; not surfacing
        // this would hide a misconfigured scrape endpoint.
        tracing::error!("Prometheus /metrics setup failed: {err}");
        return Err(err);
    }

    let socket = make_socket(&addr, reuse_port)?;

    let listener = tokio::net::TcpListener::from_std(socket.into())?;

    axum::serve(
        listener,
        application
            .router()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    application
        .flush()
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e })?;
    tracing::info!("Server shutdown completed");
    Ok(())
}

/// Block until the process receives SIGINT (Ctrl-C) or SIGTERM
/// (systemd / docker stop / K8s pod eviction). Returns once EITHER
/// arrives — no distinction between them at the caller: a signal
/// is a signal, drain and exit.
///
/// On non-Unix (Windows), the `terminate` arm is a never-resolving
/// future so only Ctrl-C works — which matches how Windows expects
/// service shutdown to be signalled anyway.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!("failed to install Ctrl-C handler: {err}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(err) => {
                tracing::warn!("failed to install SIGTERM handler: {err}");
                // Fall through to a pending future so tokio::select! doesn't
                // spin — Ctrl-C is still armed.
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("SIGINT received, initiating graceful shutdown"),
        _ = terminate => tracing::info!("SIGTERM received, initiating graceful shutdown"),
    }
}
