//! HTTP API, served under the configured base path. The frontend reads an
//! inspection record from the Nexus inspection API and submits it here; the
//! server reads no other service and authorizes nothing itself, as Nexus
//! authenticates and authorizes every request it forwards.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tower_http::trace::TraceLayer;

use crate::{
    context::{self, ContextInput, DataContext},
    document::{ReportDocument, TemplateRef},
    engine::{Engine, RenderInput, filters::parse_offset},
    error::{Error, Result, TemplateIssue},
    pdf::PdfRenderer,
    record::RecordInput,
    template::{
        ReportTemplate,
        registry::{Registry, Selection, TemplateEntry},
    },
};

pub struct AppState {
    pub engine: Arc<Engine>,
    pub registry: Arc<Registry>,
    pub pdf: Arc<PdfRenderer>,
}

type Shared = Arc<AppState>;

/// Routes the API under `base_path`, such as
/// `/kapis/inspection-report.nexus.kubesphere.io/v1alpha1`; the probes stay
/// at the root. Request bodies are limited to `max_body_bytes`.
pub fn router(state: AppState, base_path: &str, max_body_bytes: usize) -> Router {
    let api = Router::new()
        .route("/reports", post(create_report))
        .route("/reports/export", post(export_report))
        .route("/contexts", post(create_context))
        .route("/previews", post(preview))
        .route("/templates", get(list_templates))
        .route("/templates/{name}", get(get_template))
        .layer(DefaultBodyLimit::max(max_body_bytes));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .nest(base_path, api)
        .layer(TraceLayer::new_for_http())
        .with_state(Arc::new(state))
}

/// `Json` that rejects with a JSON error, as every other failure does.
pub struct JsonBody<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| JsonBody(value))
            .map_err(|rejection| Error::InvalidRequest {
                status: rejection.status().as_u16(),
                message: rejection.body_text(),
            })
    }
}

async fn ready(State(state): State<Shared>) -> impl IntoResponse {
    if state.registry.is_ready() {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "templates not loaded")
    }
}

/// How to present a record, shared by every request that renders one.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RenderOptions {
    /// Report language, such as `zh` or `en`; `zh` by default.
    pub lang: Option<String>,
    /// Time zone of times in the report, such as `+08:00`; UTC by default.
    pub tz: Option<String>,
}

/// Body of `POST /contexts`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContextBody {
    #[serde(flatten)]
    pub record: RecordInput,
    #[serde(flatten)]
    pub options: RenderOptions,
}

/// Body of `POST /reports`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReportBody {
    #[serde(flatten)]
    pub record: RecordInput,
    #[serde(flatten)]
    pub options: RenderOptions,
    /// Template to render with; the platform default when unset.
    pub template: Option<String>,
}

/// Body of `POST /reports/export`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExportBody {
    #[serde(flatten)]
    pub report: ReportBody,
    /// Name of the PDF.
    pub name: String,
}

/// Body of `POST /previews`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PreviewBody {
    #[serde(flatten)]
    pub record: RecordInput,
    #[serde(flatten)]
    pub options: RenderOptions,
    /// The template to try, as YAML.
    pub source: String,
}

/// The data context of a record, with the language and time zone checked.
fn data_context(record: &RecordInput, options: &RenderOptions) -> Result<DataContext> {
    let lang = options
        .lang
        .as_deref()
        .map(str::trim)
        .filter(|lang| !lang.is_empty())
        .unwrap_or("zh");
    let timezone = options.tz.as_deref().unwrap_or("+00:00");
    if parse_offset(timezone).is_none() {
        return Err(Error::bad_request(format!("unknown time zone {timezone}")));
    }
    Ok(context::build(ContextInput {
        lang,
        timezone,
        scope: record.scope,
        task: &record.task,
        plan: record.plan.as_ref(),
        results: &record.results,
    }))
}

async fn render(
    state: &AppState,
    template: Arc<ReportTemplate>,
    template_ref: TemplateRef,
    context: DataContext,
) -> Result<ReportDocument> {
    let engine = state.engine.clone();
    let budget = engine.limits().timeout + Duration::from_secs(2);
    let job = tokio::task::spawn_blocking(move || {
        engine.render(RenderInput {
            template: &template,
            template_ref,
            context: &context,
            notices: Vec::new(),
        })
    });
    match tokio::time::timeout(budget, job).await {
        Ok(Ok(document)) => Ok(document),
        Ok(Err(error)) => Err(Error::internal(format!("rendering failed: {error}"))),
        Err(_) => Err(Error::RenderTimeout),
    }
}

/// The report of `context` with the template `template` names.
async fn report(
    state: &AppState,
    template: Option<&str>,
    context: DataContext,
) -> Result<ReportDocument> {
    let Selection {
        template,
        reference,
    } = state.registry.select(template)?;
    render(state, template, reference, context).await
}

async fn create_report(
    State(state): State<Shared>,
    JsonBody(body): JsonBody<ReportBody>,
) -> Result<Json<ReportDocument>> {
    let context = data_context(&body.record, &body.options)?;
    Ok(Json(
        report(&state, body.template.as_deref(), context).await?,
    ))
}

async fn export_report(
    State(state): State<Shared>,
    JsonBody(body): JsonBody<ExportBody>,
) -> Result<Response> {
    let name = body.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(Error::bad_request(
            "the report name must have 1 to 200 characters",
        ));
    }
    let ReportBody {
        record,
        options,
        template,
    } = &body.report;
    let task = record.task.metadata.name.clone();
    if !record.task.is_finished() {
        return Err(Error::NotFinished { name: task });
    }
    // Judge clusters as the report does, so the page and the PDF agree. An
    // empty PDF helps no one; a page report still shows the failures.
    let context = data_context(record, options)?;
    if context
        .clusters
        .iter()
        .all(|cluster| cluster.error.is_some())
    {
        return Err(Error::NothingToExport { name: task });
    }
    let document = report(&state, template.as_deref(), context).await?;
    let renderer = state.pdf.clone();
    let pdf_name = name.clone();
    let has_errors = document.blocks.iter().any(|block| block.has_error());
    let pdf = tokio::task::spawn_blocking(move || renderer.render(&document, &pdf_name))
        .await
        .map_err(|error| Error::internal(format!("rendering the PDF failed: {error}")))??;
    let mut response = (StatusCode::OK, pdf).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    if let Ok(value) = HeaderValue::from_str(&content_disposition(&name)) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if has_errors {
        headers.insert("x-report-has-errors", HeaderValue::from_static("true"));
    }
    Ok(response)
}

/// `attachment` with an ASCII fallback and the UTF-8 name (RFC 6266).
fn content_disposition(name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " -_.()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for byte in format!("{name}.pdf").bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename=\"{fallback}.pdf\"; filename*=UTF-8''{encoded}")
}

async fn create_context(JsonBody(body): JsonBody<ContextBody>) -> Result<Json<DataContext>> {
    Ok(Json(data_context(&body.record, &body.options)?))
}

async fn preview(
    State(state): State<Shared>,
    JsonBody(body): JsonBody<PreviewBody>,
) -> Result<Json<ReportDocument>> {
    let template =
        state
            .registry
            .compile(&body.source)
            .map_err(|issues| Error::InvalidTemplate {
                message: format!("{} problem(s) found", issues.len()),
                issues,
            })?;
    let context = data_context(&body.record, &body.options)?;
    let document = render(
        &state,
        Arc::new(template),
        TemplateRef {
            name: "preview".into(),
            builtin: false,
        },
        context,
    )
    .await?;
    Ok(Json(document))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateSummary {
    pub name: String,
    pub display_name: std::collections::BTreeMap<String, String>,
    pub description: std::collections::BTreeMap<String, String>,
    pub builtin: bool,
    /// Whether reports without a chosen template use it.
    pub default: bool,
    pub default_label: bool,
    pub version: String,
    /// `ready`, `stale` (the last read failed; an older version renders)
    /// or `failed` (no version loads).
    pub status: &'static str,
    pub issues: Vec<TemplateIssue>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateDetail {
    #[serde(flatten)]
    pub summary: TemplateSummary,
    /// The template as last read.
    pub source: String,
}

fn summary(entry: &TemplateEntry, default: &str) -> TemplateSummary {
    let template = entry.template();
    let status = match (template.is_some(), entry.issues.is_empty()) {
        (true, true) => "ready",
        (true, false) => "stale",
        (false, _) => "failed",
    };
    TemplateSummary {
        name: entry.name.clone(),
        display_name: template.map(|t| t.display_name.clone()).unwrap_or_default(),
        description: template.map(|t| t.description.clone()).unwrap_or_default(),
        builtin: entry.builtin,
        default: entry.name == default,
        default_label: entry.default_label,
        version: entry.version.clone(),
        status,
        issues: entry.issues.clone(),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateList {
    pub items: Vec<TemplateSummary>,
    /// More than one template carries the default label; the first by name wins.
    pub default_conflict: Vec<String>,
}

async fn list_templates(State(state): State<Shared>) -> Json<TemplateList> {
    let default = state.registry.default_entry().name;
    let labeled = state.registry.default_labels();
    Json(TemplateList {
        items: state
            .registry
            .list()
            .iter()
            .map(|entry| summary(entry, &default))
            .collect(),
        default_conflict: if labeled.len() > 1 {
            labeled
        } else {
            Vec::new()
        },
    })
}

async fn get_template(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Result<Json<TemplateDetail>> {
    let entry = state
        .registry
        .get(&name)
        .ok_or_else(|| Error::TemplateNotFound { name: name.clone() })?;
    let default = state.registry.default_entry().name;
    Ok(Json(TemplateDetail {
        summary: summary(&entry, &default),
        source: entry.source.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_attachments() {
        assert_eq!(
            content_disposition("巡检报告 - 2026-12-01"),
            "attachment; filename=\"____ - 2026-12-01.pdf\"; filename*=UTF-8''%E5%B7%A1%E6%A3%80%E6%8A%A5%E5%91%8A%20-%202026-12-01.pdf"
        );
    }
}
