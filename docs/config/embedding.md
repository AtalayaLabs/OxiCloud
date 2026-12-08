# Embedding the HTTP application

The `oxicloud` library exposes `application_host::Application` for hosts that
supply their own listener and process lifecycle. The standalone executable uses
the same application builder.

```rust,no_run
use oxicloud::{application_host::Application, common::config::AppConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let application = Application::build(AppConfig::from_env()).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8086").await?;
    axum::serve(
        listener,
        application.router().into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
    .await?;
    application.flush().await?;
    Ok(())
}
```

`build` initializes the configured PostgreSQL pools, applies existing migrations,
constructs storage and application services, starts their background tasks and
assembles the HTTP router. Authentication, authorization, rate limits, protocol
routes, compression and security headers use the standalone application's
existing assembly. Configuration requirements and startup checks also apply to
embedded hosts.

The builder binds no listener and installs no process signal handler, tracing
subscriber or global allocator. The router includes the configured base path.
Hosts can clone it into their application; they must supply connection metadata
for routes that extract `ConnectInfo<SocketAddr>`.

`state()` exposes the application state to trusted Rust integrations. Browser
requests continue through the configured authentication and authorization
middleware. Exposing state through this API supplies no HTTP identity bypass.

The host drains requests, calls `flush()` to persist pending session activity,
and owns termination of the runtime running background tasks. Dropping an
`Application` alone does not stop all existing background services. A host that
needs to stop OxiCloud independently can give it a dedicated Tokio runtime in
the same process, close its database pools after draining, then stop that runtime.

The standalone binary retains command parsing, logging, allocator selection,
socket tuning, metrics-listener setup and signal handling.
