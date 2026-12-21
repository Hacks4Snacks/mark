use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use mark::api::{AppState, build_router};
use mark::config::Config;
use mark::mcp::McpServer;

fn main() -> ExitCode {
    if has_flag("--healthcheck") {
        return if run_healthcheck() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    if invoked_as_mcp() {
        return match Config::from_env()
            .and_then(McpServer::new)
            .and_then(|s| s.serve_stdio())
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("mark-mcp error: {err:#}");
                ExitCode::FAILURE
            }
        };
    }

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("failed to start tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run_server()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mark error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn has_flag(flag: &str) -> bool {
    std::env::args_os().skip(1).any(|arg| arg == flag)
}

fn invoked_as_mcp() -> bool {
    let mut args = std::env::args_os();
    let invoked_name = args
        .next()
        .and_then(|p| Path::new(&p).file_name().map(|n| n.to_os_string()));
    if invoked_name
        .as_deref()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "mark-mcp" || n == "mark-mcp.exe")
    {
        return true;
    }
    args.next().is_some_and(|a| a == "mcp")
}

fn run_healthcheck() -> bool {
    let port: u16 = std::env::var("MARK_PORT")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(8765);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_secs(3);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if stream
        .write_all(b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut buf = [0u8; 64];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = std::str::from_utf8(&buf[..n]).unwrap_or("");
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

async fn run_server() -> Result<()> {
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
    println!("Mark - http://{}:{}", cfg.host, cfg.port);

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
