use std::sync::Arc;

use report_pdf::{
    config::Config,
    error::{Error, Result},
    render::PdfRenderer,
    server::{AppState, router},
};
use tokio::sync::Semaphore;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let config = Config::load()?;

    let fonts = config.fonts.dirs.clone();
    let max_logo_bytes = config.render.max_logo_bytes;
    let renderer = tokio::task::spawn_blocking(move || PdfRenderer::new(&fonts, max_logo_bytes))
        .await
        .map_err(|error| Error::Internal {
            message: format!("loading fonts failed: {error}"),
        })?;
    let concurrency = config.render.concurrency();
    let state = AppState {
        renderer: Arc::new(renderer),
        permits: Arc::new(Semaphore::new(concurrency)),
    };

    let address = format!("{}:{}", config.server.host, config.server.port);
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|error| Error::Internal {
            message: format!("cannot listen on {address}: {error}"),
        })?;
    tracing::info!(%address, concurrency, "PDF renderer is listening");
    axum::serve(listener, router(state, config.server.max_body_bytes))
        .with_graceful_shutdown(shutdown())
        .await
        .map_err(|error| Error::Internal {
            message: format!("server failed: {error}"),
        })
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
