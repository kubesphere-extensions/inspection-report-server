//! HTTP API, served under the configured base path. The frontend reads an
//! inspection record from the Nexus inspection API and submits it here; the
//! server reads no inspection data itself and authorizes nothing, as Nexus
//! authenticates and authorizes every request it forwards. Custom templates
//! are written to the template store with the server's own identity and
//! record the user Nexus names as their creator and last editor.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request, State},
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use report_document::{
    ReportDocument, TemplateRef,
    request::{PdfRequest, check_name},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tower_http::trace::TraceLayer;

use crate::{
    context::{self, ContextInput, DataContext},
    engine::{Engine, RenderInput, filters::parse_offset},
    error::{Error, Result, TemplateIssue},
    pdf::PdfClient,
    record::RecordInput,
    template::{
        FALLBACK_TEMPLATE, ReportTemplate,
        crd::{BUILTIN_SCOPE, PLATFORM_SCOPE, TemplateTarget, is_valid_name},
        is_builtin_name,
        registry::{Change, CustomSource, Registry, Selection, TemplateEntry},
        store::TemplateStore,
    },
};

pub struct AppState {
    pub engine: Arc<Engine>,
    pub registry: Arc<Registry>,
    pub pdf: Arc<PdfClient>,
    /// Where custom templates are written; template writes fail without it.
    pub store: Option<Arc<dyn TemplateStore>>,
    /// How long a template write waits for the watch to deliver it, such
    /// as [`DELIVERY_TIMEOUT`].
    pub delivery_timeout: Duration,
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
        .route("/templates", get(list_templates).post(create_template))
        .route(
            "/templates/{name}",
            get(get_template)
                .put(update_template)
                .delete(delete_template),
        )
        .route("/default-template", put(set_default_template))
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

/// The user Nexus names in `X-Remote-User`, if any. Nexus sets it on every
/// request it forwards and the NetworkPolicy admits no one else, so the
/// server takes it as given; it only records who changed a template.
pub struct RemoteUser(pub Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for RemoteUser {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .headers
                .get("x-remote-user")
                .and_then(|value| remote_user(value.as_bytes())),
        ))
    }
}

/// A user name as sent: UTF-8, since names need not be ASCII, without
/// surrounding whitespace, and with no control characters.
fn remote_user(value: &[u8]) -> Option<String> {
    let user = std::str::from_utf8(value).ok()?.trim();
    (!user.is_empty() && !user.chars().any(char::is_control)).then(|| user.to_owned())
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

/// Body of `POST /templates`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTemplateBody {
    /// Template name: 1 to 63 lowercase letters, digits and `-`, starting
    /// and ending with a letter or digit. Built-in names are taken.
    pub name: String,
    /// The template, as YAML.
    pub source: String,
}

/// Body of `PUT /templates/{name}`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateTemplateBody {
    /// The template, as YAML.
    pub source: String,
    /// The `version` the edit is based on, from `GET /templates/{name}`;
    /// the update fails with 409 if the template has changed since. Unset
    /// overwrites whatever is stored.
    pub version: Option<String>,
}

/// Body of `PUT /default-template`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DefaultTemplateBody {
    /// The template reports use when they name none: a platform template
    /// that loads, or the built-in `generic`.
    pub name: String,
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
    let name = check_name(&body.name)
        .map_err(Error::bad_request)?
        .to_owned();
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
    let has_errors = document.blocks.iter().any(|block| block.has_error());
    let pdf = state
        .pdf
        .render(&PdfRequest {
            name: name.clone(),
            document,
        })
        .await?;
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

/// Parses and checks a template a request submits.
fn compile(state: &AppState, source: &str) -> Result<ReportTemplate> {
    state
        .registry
        .compile(source)
        .map_err(|issues| Error::InvalidTemplate {
            message: format!("{} problem(s) found", issues.len()),
            issues,
        })
}

async fn preview(
    State(state): State<Shared>,
    JsonBody(body): JsonBody<PreviewBody>,
) -> Result<Json<ReportDocument>> {
    let template = compile(&state, &body.source)?;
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
    pub version: String,
    /// Who created the template and who last changed it, as Nexus named
    /// them; null for built-ins and templates written without Nexus.
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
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
        version: entry.version.clone(),
        created_by: entry.created_by.clone(),
        updated_by: entry.updated_by.clone(),
        status,
        issues: entry.issues.clone(),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateList {
    pub items: Vec<TemplateSummary>,
    /// The template set as the platform default, null when none is. Reports
    /// use `generic` instead while it is gone or does not load; the item
    /// marked `default` is the one in effect.
    pub default_template: Option<DefaultTemplate>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefaultTemplate {
    /// `builtin` or `platform`.
    pub scope: String,
    pub name: String,
    /// Who set it, as Nexus named them.
    pub updated_by: Option<String>,
}

async fn list_templates(State(state): State<Shared>) -> Json<TemplateList> {
    let default = state.registry.default_entry().name;
    Json(TemplateList {
        items: state
            .registry
            .list()
            .iter()
            .map(|entry| summary(entry, &default))
            .collect(),
        default_template: state
            .registry
            .default_pointer()
            .map(|pointer| DefaultTemplate {
                scope: pointer.target.scope,
                name: pointer.target.name,
                updated_by: pointer.updated_by,
            }),
    })
}

fn detail(state: &AppState, name: &str) -> Result<TemplateDetail> {
    let entry = state
        .registry
        .get(name)
        .ok_or_else(|| Error::TemplateNotFound {
            name: name.to_owned(),
        })?;
    let default = state.registry.default_entry().name;
    Ok(TemplateDetail {
        summary: summary(&entry, &default),
        source: entry.source.clone(),
    })
}

async fn get_template(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Result<Json<TemplateDetail>> {
    Ok(Json(detail(&state, &name)?))
}

fn store(state: &AppState) -> Result<&dyn TemplateStore> {
    state.store.as_deref().ok_or(Error::NoTemplateStore)
}

/// Refuses writes to built-in templates; no template has an invalid name.
fn writable(name: &str) -> Result<()> {
    if !is_valid_name(name) {
        return Err(Error::TemplateNotFound {
            name: name.to_owned(),
        });
    }
    if is_builtin_name(name) {
        return Err(Error::TemplateReadOnly {
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// Checks and stores a new template, which renders as soon as this returns.
async fn create_template(
    State(state): State<Shared>,
    RemoteUser(user): RemoteUser,
    JsonBody(body): JsonBody<CreateTemplateBody>,
) -> Result<(StatusCode, Json<TemplateDetail>)> {
    let store = store(&state)?;
    let CreateTemplateBody { name, source } = body;
    if !is_valid_name(&name) {
        return Err(Error::bad_request(format!(
            "invalid template name {name:?}: use 1 to 63 lowercase letters, digits or '-', \
             starting and ending with a letter or digit"
        )));
    }
    if is_builtin_name(&name) {
        return Err(Error::TemplateExists { name });
    }
    compile(&state, &source)?;
    let stored = store.create(name, source, user).await?;
    Ok(written(&state, stored, StatusCode::CREATED).await)
}

/// How long a write waits by default for the watch to deliver it.
pub const DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Waits until the registry took in a write, so the caller's next request
/// sees it or something newer. The watch alone changes the registry, in
/// order; a write applied here could undo a later change. A write the watch
/// has not delivered in time is stored but not in effect yet, and answers
/// `202 Accepted` instead of `success`.
async fn delivered(state: &AppState, change: Change, success: StatusCode) -> StatusCode {
    if state
        .registry
        .wait_for(&change, state.delivery_timeout)
        .await
    {
        return success;
    }
    tracing::warn!(
        ?change,
        "the template watch has not delivered a write yet; it applies once it does"
    );
    StatusCode::ACCEPTED
}

/// Answers with the version written, once the registry has it.
async fn written(
    state: &AppState,
    stored: CustomSource,
    success: StatusCode,
) -> (StatusCode, Json<TemplateDetail>) {
    let change = Change::Stored {
        name: stored.name.clone(),
        version: stored.version.clone(),
    };
    let status = delivered(state, change, success).await;
    let entry = state.registry.entry_of(stored);
    let default = state.registry.default_entry().name;
    let detail = TemplateDetail {
        summary: summary(&entry, &default),
        source: entry.source.clone(),
    };
    (status, Json(detail))
}

/// Checks and stores a new version of a custom template.
async fn update_template(
    State(state): State<Shared>,
    Path(name): Path<String>,
    RemoteUser(user): RemoteUser,
    JsonBody(body): JsonBody<UpdateTemplateBody>,
) -> Result<(StatusCode, Json<TemplateDetail>)> {
    let store = store(&state)?;
    writable(&name)?;
    compile(&state, &body.source)?;
    let stored = store.update(name, body.source, body.version, user).await?;
    Ok(written(&state, stored, StatusCode::OK).await)
}

/// Deletes a custom template. Reports that name it fail with 404 after; if
/// it was the platform default, reports that name none use `generic`.
async fn delete_template(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Result<StatusCode> {
    let store = store(&state)?;
    writable(&name)?;
    let version = store.delete(name.clone()).await?;
    let change = Change::Deleted { name, version };
    Ok(delivered(&state, change, StatusCode::NO_CONTENT).await)
}

/// Points the platform default at a template: a platform template that
/// loads, or the built-in fallback. Reports that name no template use it
/// as soon as this returns.
async fn set_default_template(
    State(state): State<Shared>,
    RemoteUser(user): RemoteUser,
    JsonBody(body): JsonBody<DefaultTemplateBody>,
) -> Result<StatusCode> {
    let store = store(&state)?;
    let DefaultTemplateBody { name } = body;
    let scope = if name == FALLBACK_TEMPLATE {
        BUILTIN_SCOPE
    } else if is_builtin_name(&name) {
        return Err(Error::TemplateReadOnly { name });
    } else {
        // A template that does not load is passed over, so it could not
        // become the default.
        if !state
            .registry
            .get(&name)
            .is_some_and(|entry| !entry.builtin && entry.template().is_some())
        {
            return Err(Error::TemplateNotFound { name });
        }
        PLATFORM_SCOPE
    };
    let target = TemplateTarget {
        scope: scope.to_owned(),
        name,
    };
    let version = store.set_default(target, user).await?;
    Ok(delivered(&state, Change::Default { version }, StatusCode::NO_CONTENT).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_remote_users() {
        assert_eq!(remote_user(b" alice ").as_deref(), Some("alice"));
        assert_eq!(remote_user("张三".as_bytes()).as_deref(), Some("张三"));
        for value in [&b""[..], b"  ", b"a\x7fb", b"\xff"] {
            assert_eq!(remote_user(value), None, "{value:?}");
        }
    }

    #[test]
    fn names_attachments() {
        assert_eq!(
            content_disposition("巡检报告 - 2026-12-01"),
            "attachment; filename=\"____ - 2026-12-01.pdf\"; filename*=UTF-8''%E5%B7%A1%E6%A3%80%E6%8A%A5%E5%91%8A%20-%202026-12-01.pdf"
        );
    }
}
