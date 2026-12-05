//! HTTP API. Reached only in the cluster by the template services, which
//! send a report document and receive its PDF; it reads and stores nothing.

use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State, rejection::BytesRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use report_document::{
    SUPPORTED_DOCUMENT_VERSIONS,
    request::{PdfRequest, check_name},
};
use tokio::sync::Semaphore;
use tower_http::trace::TraceLayer;

use crate::{
    error::{Error, Result},
    render::PdfRenderer,
};

pub struct AppState {
    pub renderer: Arc<PdfRenderer>,
    /// One permit per PDF compiled at once.
    pub permits: Arc<Semaphore>,
}

/// Routes `POST /pdf` and the probes. Request bodies are limited to
/// `max_body_bytes`.
pub fn router(state: AppState, max_body_bytes: usize) -> Router {
    Router::new()
        .route("/pdf", post(render_pdf))
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .route("/healthz", get(|| async { "ok" }))
        // Fonts load before the server listens, so it is ready once up.
        .route("/readyz", get(|| async { "ok" }))
        .layer(TraceLayer::new_for_http())
        .with_state(Arc::new(state))
}

async fn render_pdf(
    State(state): State<Arc<AppState>>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response> {
    let body = body.map_err(|rejection| Error::InvalidRequest {
        status: rejection.status(),
        message: rejection.body_text(),
    })?;
    let request = parse(&body)?;
    let name = check_name(&request.name)
        .map_err(|message| Error::InvalidDocument { message })?
        .to_owned();
    let permit = state
        .permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Error::Internal {
            message: "the renderer is shutting down".into(),
        })?;
    let renderer = state.renderer.clone();
    // The compile holds the permit until it ends: Typst cannot be stopped,
    // so a caller that gives up must not free a slot for the next one while
    // its compile still runs.
    let pdf = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        renderer.render(&request.document, &name)
    })
    .await
    .map_err(|error| Error::Internal {
        message: format!("rendering the PDF failed: {error}"),
    })??;
    let mut response = (StatusCode::OK, pdf).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    Ok(response)
}

/// Reads the request, checking the document's version before its shape:
/// a document of a version this renderer does not know may not parse as
/// the current one, and the caller needs to learn that the versions differ.
fn parse(body: &[u8]) -> Result<PdfRequest> {
    let invalid = |message: String| Error::InvalidRequest {
        status: StatusCode::BAD_REQUEST,
        message,
    };
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|error| invalid(format!("the body is not JSON: {error}")))?;
    let version = value
        .pointer("/document/schemaVersion")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid("document.schemaVersion must be a number".into()))?;
    if !SUPPORTED_DOCUMENT_VERSIONS
        .iter()
        .any(|supported| u64::from(*supported) == version)
    {
        return Err(Error::UnsupportedVersion { version });
    }
    serde_json::from_value(value).map_err(|error| invalid(format!("invalid request: {error}")))
}
