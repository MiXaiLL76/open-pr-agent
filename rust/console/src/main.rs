//! `pr_agent_console`: the web console server.
//!
//! Run: `pr_agent_console` with `CONSOLE_PUBLIC_URL`, `CONSOLE_SECRET_KEY`
//! and the `OIDC_*` variables set (PORT env, default 3000).

use std::net::SocketAddr;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let config = match console::config::Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("pr_agent_console: {error}");
            return ExitCode::from(2);
        }
    };
    if matches!(config.auth, console::config::AuthMode::Disabled { .. }) {
        eprintln!(
            "pr_agent_console: CONSOLE_DEV_NO_AUTH is set: there is no sign-in and every visitor is an administrator. Use it on a developer machine only."
        );
    }
    let port = config.port;
    let state = match console::AppState::new(config).await {
        Ok(state) => state,
        Err(error) => {
            eprintln!("pr_agent_console: {error}");
            return ExitCode::from(1);
        }
    };
    let address = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!(
                "pr_agent_console: cannot listen on {address}: {error}. Set PORT to a free port."
            );
            return ExitCode::from(1);
        }
    };
    eprintln!("pr_agent_console listening on http://{address}");
    let serving = axum::serve(listener, console::router(state)).with_graceful_shutdown(shutdown());
    if let Err(error) = serving.await {
        eprintln!("pr_agent_console: server error: {error}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// Resolve on Ctrl-C or SIGTERM. A container's first process gets no default
/// signal handling, so without this `docker stop` would wait and then kill.
async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
