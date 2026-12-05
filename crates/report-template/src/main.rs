use std::sync::Arc;

use report_template::{
    config::Config,
    engine::Engine,
    error::{Error, Result},
    pdf::PdfClient,
    server::{AppState, DELIVERY_TIMEOUT, TenantRoutes, router},
    template::{
        crd::is_valid_name,
        registry::{CustomSource, Registry, watch},
        store::{CrdStore, TemplateStore},
    },
};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let config = Config::load()?;
    let base_path = config.server.base_path()?.to_owned();
    let tenants = if config.tenant_templates.enabled {
        Some(TenantRoutes {
            service: config.tenant_templates.service()?.to_owned(),
            max_templates: config.tenant_templates.max_per_tenant,
        })
    } else {
        None
    };

    let engine = Arc::new(Engine::new(config.render.limits()));
    let registry = Arc::new(Registry::new(engine.clone(), config.templates.max_bytes)?);
    // Templates read from a directory or not at all cannot be written.
    let mut store: Option<Arc<dyn TemplateStore>> = None;
    if let Some(dir) = &config.templates.dir {
        registry.replace(read_dir_templates(dir)?);
        registry.set_ready();
    } else if config.templates.watch {
        let client = kube::Client::try_default()
            .await
            .map_err(|error| Error::internal(format!("cannot reach Kubernetes: {error}")))?;
        let namespace = config
            .templates
            .namespace
            .clone()
            .unwrap_or_else(|| client.default_namespace().to_owned());
        store = Some(Arc::new(CrdStore::new(client.clone(), &namespace)));
        tokio::spawn(watch(client, namespace, registry.clone()));
    } else {
        registry.set_ready();
    }

    let pdf = PdfClient::new(
        &config.pdf.url,
        std::time::Duration::from_secs(config.pdf.timeout_seconds),
    )?;

    let state = AppState {
        engine,
        registry,
        pdf: Arc::new(pdf),
        store,
        delivery_timeout: DELIVERY_TIMEOUT,
        tenants,
    };

    let address = format!("{}:{}", config.server.host, config.server.port);
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|error| Error::internal(format!("cannot listen on {address}: {error}")))?;
    tracing::info!(
        %address,
        %base_path,
        pdf = %config.pdf.url,
        tenants = config.tenant_templates.enabled,
        "inspection report server is listening"
    );
    axum::serve(
        listener,
        router(state, &base_path, config.server.max_body_bytes),
    )
    .with_graceful_shutdown(shutdown())
    .await
    .map_err(|error| Error::internal(format!("server failed: {error}")))
}

/// Custom templates from `*.yaml` files, named by file stem.
fn read_dir_templates(dir: &std::path::Path) -> Result<Vec<CustomSource>> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| Error::internal(format!("cannot read {}: {error}", dir.display())))?;
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if !is_valid_name(name) {
            tracing::warn!(path = %path.display(), "no template can have the file's name; skipped");
            continue;
        }
        items.push(CustomSource::platform(
            name,
            std::fs::read_to_string(&path).ok(),
            "file",
        ));
    }
    Ok(items)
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
