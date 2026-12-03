//! `pager-collector tracon`: the Tracon plugin contract on a Unix socket.
//!
//! The node starts this with `--socket <path> --data <dir>` and an empty
//! environment but for `TRACON_PLUGIN_TOKEN`, `TRACON_NODE_KEY` and
//! `TRACON_CONTRACT=1`. It serves the same read-only tools as `mcp`, over MCP
//! streamable HTTP, against the archive in `--data`. It never creates,
//! migrates or prunes that archive: `pager-collector serve` owns it.

use std::{
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::Path,
    sync::Arc,
};

use anyhow::{bail, Context, Result};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;

use crate::{
    contract::{Start, Verifier},
    diagnostics,
    mcp::McpServer,
};

pub const PLUGIN_NAME: &str = "pager";

pub async fn serve(socket: &Path, data: &Path, start: Start) -> Result<()> {
    let listener = bind(socket)?;
    let verifier = Arc::new(Verifier::new(PLUGIN_NAME, start));
    let handler = McpServer::new(
        data.join("archive.sqlite3"),
        data.join(diagnostics::FILE_NAME),
        Some(verifier),
    );
    let ct = CancellationToken::new();
    // The socket is reachable only through the node's private directory, so
    // there is no Host header worth checking.
    let config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_cancellation_token(ct.child_token());
    let service: StreamableHttpService<McpServer, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(handler.clone()), Default::default(), config);
    let router = axum::Router::new().route_service("/", service);

    tracing::info!(socket = %socket.display(), "serving the Tracon plugin contract");
    let shutdown = {
        let ct = ct.clone();
        async move {
            shutdown_signal().await;
            ct.cancel();
        }
    };
    let served = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await;
    let _ = std::fs::remove_file(socket);
    served.context("the plugin server stopped")
}

fn bind(socket: &Path) -> Result<UnixListener> {
    if let Ok(meta) = std::fs::symlink_metadata(socket) {
        if !meta.file_type().is_socket() {
            bail!("{} exists and is not a socket", socket.display());
        }
        std::fs::remove_file(socket)
            .with_context(|| format!("cannot remove the stale socket {}", socket.display()))?;
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("cannot restrict {}", socket.display()))?;
    Ok(listener)
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            match term.as_mut() {
                Some(t) => { t.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}
