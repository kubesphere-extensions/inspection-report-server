//! HTTP API, served under the configured base path. Every API request carries the caller's `Authorization`,
//! which the server passes to the Nexus inspection API; the server itself
//! does not authorize.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{FromRequest, FromRequestParts, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tower_http::trace::TraceLayer;

use crate::{
    cache::{CacheKey, ReportCache},
    context::{self, ContextInput, DataContext},
    document::{ReportDocument, TemplateRef},
    engine::{Engine, RenderInput, filters::parse_offset},
    error::{Error, Result, TemplateIssue},
    nexus::{InspectionSource, PlanDto, ScopeParams, TaskDto},
    pdf::PdfRenderer,
    template::{
        ReportTemplate,
        registry::{Registry, Selection, TemplateEntry},
    },
};

pub struct AppState {
    pub engine: Arc<Engine>,
    pub registry: Arc<Registry>,
    pub source: Arc<dyn InspectionSource>,
    pub cache: ReportCache,
    pub pdf: Arc<PdfRenderer>,
}

type Shared = Arc<AppState>;

/// Routes the API under `base_path`, such as
/// `/kapis/inspection-report.nexus.kubesphere.io/v1alpha1`; the probes stay
/// at the root.
pub fn router(state: AppState, base_path: &str) -> Router {
    let api = Router::new()
        .route("/tasks/{task}/report", get(get_report))
        .route("/tasks/{task}/report/export", post(export_report))
        .route("/tasks/{task}/context", get(get_context))
        .route("/templates", get(list_templates))
        .route("/templates/{name}", get(get_template))
        .route("/previews", post(preview))
        .layer(middleware::from_fn(require_auth));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .nest(base_path, api)
        .layer(TraceLayer::new_for_http())
        .with_state(Arc::new(state))
}

/// `Query` that rejects with a JSON error, as every other failure does.
pub struct JsonQuery<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for JsonQuery<T> {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| JsonQuery(value))
            .map_err(|rejection| Error::InvalidRequest {
                status: rejection.status().as_u16(),
                message: rejection.body_text(),
            })
    }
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

async fn require_auth(request: Request, next: Next) -> Response {
    if request.headers().get(header::AUTHORIZATION).is_none() {
        return Error::MissingAuth.into_response();
    }
    next.run(request).await
}

fn authorization(headers: &HeaderMap) -> Result<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .ok_or(Error::MissingAuth)
}

async fn ready(State(state): State<Shared>) -> impl IntoResponse {
    if state.registry.is_ready() {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "templates not loaded")
    }
}

/// Parameters every record request takes.
#[derive(Debug, Deserialize)]
pub struct RecordQuery {
    #[serde(flatten)]
    pub scope: ScopeParams,
    /// Report language, such as `zh` or `en`.
    pub lang: Option<String>,
    /// Template to render with instead of the inspection task's.
    pub template: Option<String>,
    /// Time zone of times in the report, such as `+08:00`.
    pub tz: Option<String>,
}

struct Request_<'a> {
    auth: &'a str,
    scope: &'a ScopeParams,
    lang: String,
    timezone: String,
}

fn request<'a>(auth: &'a str, query: &'a RecordQuery, lang: Option<&str>) -> Result<Request_<'a>> {
    query.scope.validate()?;
    let lang = lang
        .or(query.lang.as_deref())
        .map(str::trim)
        .filter(|lang| !lang.is_empty())
        .unwrap_or("zh")
        .to_owned();
    let timezone = query.tz.clone().unwrap_or_else(|| "+00:00".to_owned());
    if parse_offset(&timezone).is_none() {
        return Err(Error::bad_request(format!("unknown time zone {timezone}")));
    }
    Ok(Request_ {
        auth,
        scope: &query.scope,
        lang,
        timezone,
    })
}

/// The record and its inspection task, read with the caller's credentials.
async fn read_record(
    state: &AppState,
    request: &Request_<'_>,
    name: &str,
) -> Result<(TaskDto, Option<PlanDto>)> {
    let task = state.source.task(request.auth, request.scope, name).await?;
    let plan_name = task.plan_name();
    let plan = if plan_name.is_empty() {
        None
    } else {
        state
            .source
            .plan(request.auth, request.scope, &plan_name)
            .await?
    };
    Ok((task, plan))
}

async fn data_context(
    state: &AppState,
    request: &Request_<'_>,
    task: &TaskDto,
    plan: Option<&PlanDto>,
) -> Result<DataContext> {
    let results = state
        .source
        .results(request.auth, request.scope, &task.metadata.name)
        .await?;
    Ok(context::build(ContextInput {
        lang: &request.lang,
        timezone: &request.timezone,
        scope: request.scope,
        task,
        plan,
        results: &results,
    }))
}

async fn render(
    state: &AppState,
    template: Arc<ReportTemplate>,
    template_ref: TemplateRef,
    notices: Vec<crate::document::Notice>,
    context: DataContext,
) -> Result<ReportDocument> {
    let engine = state.engine.clone();
    let budget = engine.limits().timeout + Duration::from_secs(2);
    let job = tokio::task::spawn_blocking(move || {
        engine.render(RenderInput {
            template: &template,
            template_ref,
            context: &context,
            notices,
        })
    });
    match tokio::time::timeout(budget, job).await {
        Ok(Ok(document)) => Ok(document),
        Ok(Err(error)) => Err(Error::internal(format!("rendering failed: {error}"))),
        Err(_) => Err(Error::RenderTimeout),
    }
}

/// The report of a record, and whether any cluster's results were read
/// into it.
async fn report(
    state: &AppState,
    request: &Request_<'_>,
    task: &TaskDto,
    plan: Option<&PlanDto>,
    template: Option<&str>,
) -> Result<(Arc<ReportDocument>, bool)> {
    let Selection {
        template: selected,
        reference,
        version,
        notices,
    } = state.registry.select(
        template,
        plan.and_then(PlanDto::report_template),
        &request.lang,
    )?;
    let key = CacheKey {
        scope: request.scope.clone(),
        task: task.metadata.name.clone(),
        task_uid: task.metadata.uid.clone().unwrap_or_default(),
        template: reference.name.clone(),
        template_version: version,
        plan_version: plan.map(|plan| plan.metadata.resource_version.clone().unwrap_or_default()),
        lang: request.lang.clone(),
        timezone: request.timezone.clone(),
    };
    let finished = task.is_finished();
    // The cache holds documents without the notices of the selection, which
    // depend on the inspection task rather than on the template.
    let cached = if finished {
        state.cache.get(&key).await
    } else {
        None
    };
    let (document, readable) = match cached {
        // Only documents with every cluster read are cached.
        Some(document) => (document, true),
        None => {
            let context = data_context(state, request, task, plan).await?;
            let read = context
                .clusters
                .iter()
                .filter(|cluster| cluster.error.is_none())
                .count();
            let complete = read > 0 && read == context.clusters.len();
            let document = Arc::new(render(state, selected, reference, Vec::new(), context).await?);
            // A cluster that failed to report may answer on the next read,
            // and a render that ran out of time may finish on the next one.
            if finished && complete && !document.timed_out() {
                state.cache.put(key, document.clone()).await;
            }
            (document, read > 0)
        }
    };
    if notices.is_empty() {
        return Ok((document, readable));
    }
    let mut document = ReportDocument::clone(&document);
    document.notices.splice(0..0, notices);
    Ok((Arc::new(document), readable))
}

async fn get_report(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(name): Path<String>,
    JsonQuery(query): JsonQuery<RecordQuery>,
) -> Result<Json<Arc<ReportDocument>>> {
    let auth = authorization(&headers)?;
    let request = request(&auth, &query, None)?;
    let (task, plan) = read_record(&state, &request, &name).await?;
    let (document, _) = report(
        &state,
        &request,
        &task,
        plan.as_ref(),
        query.template.as_deref(),
    )
    .await?;
    Ok(Json(document))
}

#[derive(Debug, Deserialize)]
pub struct ExportBody {
    /// Name of the PDF.
    pub name: String,
    pub lang: Option<String>,
    pub template: Option<String>,
}

async fn export_report(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(task): Path<String>,
    JsonQuery(query): JsonQuery<RecordQuery>,
    JsonBody(body): JsonBody<ExportBody>,
) -> Result<Response> {
    let auth = authorization(&headers)?;
    let name = body.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(Error::bad_request(
            "the report name must have 1 to 200 characters",
        ));
    }
    let request = request(&auth, &query, body.lang.as_deref())?;
    let template = body.template.as_deref().or(query.template.as_deref());
    let (record, plan) = read_record(&state, &request, &task).await?;
    if !record.is_finished() {
        return Err(Error::NotFinished { name: task });
    }
    let (document, readable) = report(&state, &request, &record, plan.as_ref(), template).await?;
    if !readable {
        return Err(Error::NothingToExport { name: task });
    }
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

async fn get_context(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(task): Path<String>,
    JsonQuery(query): JsonQuery<RecordQuery>,
) -> Result<Json<DataContext>> {
    let auth = authorization(&headers)?;
    let request = request(&auth, &query, None)?;
    let (task, plan) = read_record(&state, &request, &task).await?;
    Ok(Json(
        data_context(&state, &request, &task, plan.as_ref()).await?,
    ))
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

#[derive(Debug, Deserialize)]
pub struct PreviewBody {
    /// The template to try, as YAML.
    pub template: String,
    /// The record to render.
    pub task: String,
    pub lang: Option<String>,
}

async fn preview(
    State(state): State<Shared>,
    headers: HeaderMap,
    JsonQuery(query): JsonQuery<RecordQuery>,
    JsonBody(body): JsonBody<PreviewBody>,
) -> Result<Json<ReportDocument>> {
    let auth = authorization(&headers)?;
    let template =
        state
            .registry
            .compile(&body.template)
            .map_err(|issues| Error::InvalidTemplate {
                message: format!("{} problem(s) found", issues.len()),
                issues,
            })?;
    let request = request(&auth, &query, body.lang.as_deref())?;
    let (task, plan) = read_record(&state, &request, &body.task).await?;
    let context = data_context(&state, &request, &task, plan.as_ref()).await?;
    let document = render(
        &state,
        Arc::new(template),
        TemplateRef {
            name: "preview".into(),
            builtin: false,
        },
        Vec::new(),
        context,
    )
    .await?;
    Ok(Json(document))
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
