use std::net::SocketAddr;

use anyhow::Result;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use mark_rs::api::{AppState, build_router};
use mark_rs::config::Config;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = Config::from_env()?;
    cfg.ensure_dirs()?;
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port).parse()?;

    let state = AppState::new(cfg.clone())?;
    state.background.start(true);
    let bg_shutdown = state.background.clone();

    let router = build_router(state);
    let listener = TcpListener::bind(addr).await?;
    println!("Mark (Rust) - http://{}:{}", cfg.host, cfg.port);

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    bg_shutdown.stop();
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
