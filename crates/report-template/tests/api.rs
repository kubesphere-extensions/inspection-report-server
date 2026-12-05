//! The HTTP API end to end, with records submitted as the frontend does.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use futures::future::BoxFuture;
use http_body_util::BodyExt;
use report_template::{
    config::DEFAULT_BASE_PATH,
    engine::{Engine, Limits},
    error::{Error, Result},
    pdf::PdfClient,
    record::PLAN_NAME_LABEL,
    server::{AppState, DELIVERY_TIMEOUT, TenantRoutes, router},
    template::{
        crd::{Scope, TemplateTarget},
        registry::{CustomSource, DefaultPointer, Registry},
        store::TemplateStore,
    },
};
use serde_json::{Value, json};
use tower::ServiceExt;

const CUSTOM: &str = "schemaVersion: 1\ndefaultLanguage: zh\ntitle: \"Custom {{ task.name }}\"\nblocks:\n  - { kind: heading, text: \"{{ findings | length }} findings\" }\n";

/// A PDF renderer serving on a port of its own for every test, on a
/// runtime that outlives each test's.
fn pdf_renderer_url() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                sender
                    .send(format!("http://{}", listener.local_addr().unwrap()))
                    .unwrap();
                let state = report_pdf::server::AppState {
                    renderer: Arc::new(report_pdf::render::PdfRenderer::new(&[], 1 << 20)),
                    permits: Arc::new(tokio::sync::Semaphore::new(2)),
                };
                axum::serve(listener, report_pdf::server::router(state, 16 << 20))
                    .await
                    .unwrap();
            });
        });
        receiver.recv().unwrap()
    })
}

fn pdf_client() -> Arc<PdfClient> {
    Arc::new(PdfClient::new(pdf_renderer_url(), Duration::from_secs(30)).unwrap())
}

/// `path` under the API base path.
fn api(path: &str) -> String {
    format!("{DEFAULT_BASE_PATH}{path}")
}

/// Templates each tenant may have in the apps of these tests.
const MAX_TENANT_TEMPLATES: usize = 2;

fn app() -> Router {
    app_with(Limits::default(), 1 << 20)
}

fn app_with(limits: Limits, max_body_bytes: usize) -> Router {
    app_with_store(limits, max_body_bytes, |registry| {
        Some(Arc::new(MemoryStore::new(registry, Watch::InOrder)))
    })
}

/// An app whose template store `store` makes, given the registry.
fn app_with_store(
    limits: Limits,
    max_body_bytes: usize,
    store: impl FnOnce(Arc<Registry>) -> Option<Arc<dyn TemplateStore>>,
) -> Router {
    let engine = Arc::new(Engine::new(limits));
    let registry = Arc::new(Registry::new(engine.clone(), 1 << 20).unwrap());
    registry.apply(custom_template("7", CUSTOM));
    registry.set_ready();
    let store = store(registry.clone());
    let state = AppState {
        engine,
        registry,
        pdf: pdf_client(),
        store,
        delivery_timeout: DELIVERY_TIMEOUT,
        tenants: Some(TenantRoutes {
            service: "cluster-inspection".into(),
            max_templates: MAX_TENANT_TEMPLATES,
        }),
    };
    router(state, DEFAULT_BASE_PATH, max_body_bytes)
}

/// The `custom` template at `version`, which every app starts with at 7.
fn custom_template(version: &str, source: &str) -> CustomSource {
    CustomSource {
        uid: Some("uid-custom".into()),
        ..CustomSource::platform("custom", Some(source.into()), version)
    }
}

/// How the watch of a [`MemoryStore`] delivers its writes to the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Watch {
    /// Each write as it is stored.
    InOrder,
    /// Each write, then a later change of the same template that another
    /// client made before the write's response.
    ThenLaterChange,
    /// Older changes still in the stream, then each write, well after the
    /// write's response.
    Lagging,
    /// Nothing, as when the watch is reconnecting.
    Stalled,
}

/// Templates in memory, as their objects would hold them, starting with
/// the `custom` template the registry has, delivered to the registry as the
/// watch would.
struct MemoryStore {
    registry: Arc<Registry>,
    watch: Watch,
    templates: Mutex<BTreeMap<(Scope, String), CustomSource>>,
    defaults: Mutex<BTreeMap<Scope, DefaultPointer>>,
    next_version: Mutex<u64>,
}

/// A change the watch delivers.
#[derive(Clone)]
enum Event {
    Apply(CustomSource),
    Delete(Scope, String, String),
    Default(Scope, Option<DefaultPointer>),
}

impl MemoryStore {
    fn new(registry: Arc<Registry>, watch: Watch) -> Self {
        Self {
            registry,
            watch,
            templates: Mutex::new(BTreeMap::from([(
                (Scope::Platform, "custom".to_owned()),
                custom_template("7", CUSTOM),
            )])),
            defaults: Mutex::new(BTreeMap::new()),
            next_version: Mutex::new(8),
        }
    }

    fn version(&self) -> String {
        let mut next = self.next_version.lock().unwrap();
        *next += 1;
        (*next - 1).to_string()
    }

    fn deliver(registry: &Registry, event: Event) {
        match event {
            Event::Apply(item) => registry.apply(item),
            Event::Delete(scope, name, uid) => registry.remove(&scope, &name, Some(&uid)),
            Event::Default(owner, Some(pointer)) => {
                assert_eq!(owner, pointer.owner);
                registry.set_default(pointer)
            }
            Event::Default(owner, None) => registry.remove_default(&owner, None),
        }
    }

    /// Delivers a write as `watch` says; `older` is a change that came
    /// before it, `later` one another client made right after it.
    fn written(&self, write: Event, older: Event, later: impl FnOnce() -> Event) {
        match self.watch {
            Watch::InOrder => Self::deliver(&self.registry, write),
            Watch::ThenLaterChange => {
                Self::deliver(&self.registry, write);
                // Another client's change is stored too.
                let later = later();
                match &later {
                    Event::Apply(item) => {
                        let key = (item.scope.clone(), item.name.clone());
                        self.templates.lock().unwrap().insert(key, item.clone());
                    }
                    Event::Delete(scope, name, _) => {
                        let key = (scope.clone(), name.clone());
                        self.templates.lock().unwrap().remove(&key);
                    }
                    Event::Default(owner, pointer) => {
                        let mut defaults = self.defaults.lock().unwrap();
                        match pointer {
                            Some(pointer) => defaults.insert(owner.clone(), pointer.clone()),
                            None => defaults.remove(owner),
                        };
                    }
                }
                Self::deliver(&self.registry, later);
            }
            Watch::Stalled => {}
            Watch::Lagging => {
                let registry = self.registry.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    Self::deliver(&registry, older);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    Self::deliver(&registry, write);
                });
            }
        }
    }

    /// What another client wrote over `item`.
    fn other(item: &CustomSource, version: String) -> CustomSource {
        CustomSource {
            source: Some(CUSTOM.replace("Custom", "Other")),
            version,
            ..item.clone()
        }
    }
}

impl TemplateStore for MemoryStore {
    fn create(
        &self,
        scope: Scope,
        name: String,
        source: String,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let item = {
                let mut templates = self.templates.lock().unwrap();
                let key = (scope.clone(), name.clone());
                if templates.contains_key(&key) {
                    return Err(Error::TemplateExists { name });
                }
                let version = self.version();
                let item = CustomSource {
                    uid: Some(format!("uid-{name}-{version}")),
                    created_by: actor.clone(),
                    updated_by: actor,
                    scope: scope.clone(),
                    ..CustomSource::platform(&name, Some(source), &version)
                };
                templates.insert(key, item.clone());
                item
            };
            let uid = item.uid.clone().unwrap();
            // Another client deletes it right away.
            let deleted = Event::Delete(scope.clone(), name.clone(), uid.clone());
            let older = Event::Delete(scope, name, "uid-before".into());
            self.written(Event::Apply(item.clone()), older, || deleted);
            Ok(item)
        })
    }

    fn update(
        &self,
        scope: Scope,
        name: String,
        source: String,
        version: Option<String>,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let (item, previous) = {
                let mut templates = self.templates.lock().unwrap();
                let Some(item) = templates.get_mut(&(scope, name.clone())) else {
                    return Err(Error::TemplateNotFound { name });
                };
                if version.is_some_and(|version| version != item.version) {
                    return Err(Error::TemplateConflict { name });
                }
                let previous = item.clone();
                item.version = self.version();
                item.source = Some(source);
                item.updated_by = actor;
                (item.clone(), previous)
            };
            self.written(
                Event::Apply(item.clone()),
                Event::Apply(Self::other(&previous, previous.version.clone())),
                || Event::Apply(Self::other(&item, self.version())),
            );
            Ok(item)
        })
    }

    fn delete(&self, scope: Scope, name: String) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let key = (scope.clone(), name.clone());
            let Some(item) = self.templates.lock().unwrap().remove(&key) else {
                return Err(Error::TemplateNotFound { name });
            };
            let uid = item.uid.clone().unwrap();
            // Another client creates it again right away.
            let version = item.version.clone();
            self.written(
                Event::Delete(scope, name, uid.clone()),
                Event::Apply(item.clone()),
                || {
                    Event::Apply(CustomSource {
                        uid: Some(format!("{uid}-again")),
                        ..Self::other(&item, self.version())
                    })
                },
            );
            Ok(version)
        })
    }

    fn set_default(
        &self,
        owner: Scope,
        target: TemplateTarget,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let (pointer, previous) = {
                let mut defaults = self.defaults.lock().unwrap();
                let pointer = DefaultPointer {
                    owner: owner.clone(),
                    target,
                    version: self.version(),
                    updated_by: actor,
                    uid: None,
                };
                (pointer.clone(), defaults.insert(owner.clone(), pointer))
            };
            let version = pointer.version.clone();
            self.written(
                Event::Default(owner.clone(), Some(pointer.clone())),
                Event::Default(owner.clone(), previous),
                || Event::Default(owner, Some(pointer)),
            );
            Ok(version)
        })
    }

    fn remove_default(&self, owner: Scope) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move {
            let Some(previous) = self.defaults.lock().unwrap().remove(&owner) else {
                return Ok(None);
            };
            let version = previous.version.clone();
            self.written(
                Event::Default(owner.clone(), None),
                Event::Default(owner.clone(), Some(previous)),
                || Event::Default(owner, None),
            );
            Ok(Some(version))
        })
    }
}

/// A record as the Nexus inspection API returns it, with one healthy `host`
/// cluster.
fn record(name: &str, phase: &str) -> Value {
    json!({
        "task": {
            "apiVersion": "kubeeye.kubesphere.io/v1alpha2",
            "kind": "InspectTask",
            "metadata": { "name": name, "uid": format!("uid-{name}") },
            "spec": { "plan": "p" },
            "status": { "phase": phase, "startTime": "2026-11-30T08:00:00Z" }
        },
        "plan": {
            "metadata": { "name": "p" },
            "spec": { "ruleNames": [ { "name": "rules-a" } ] }
        },
        "results": [ {
            "cluster": "host",
            "result": {
                "spec": {
                    "inspectRuleTotal": { "sysctl": 1 },
                    "sysctlResult": [ { "name": "vm.swappiness", "nodeName": "n1", "value": "60", "assert": true } ]
                }
            }
        } ]
    })
}

/// `base` with the fields of `extra` set.
fn with(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Vec<u8>, http::HeaderMap) {
    call_as(app, None, method, uri, body).await
}

/// A call Nexus forwards for `user`.
async fn call_as(
    app: &Router,
    user: Option<&str>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Vec<u8>, http::HeaderMap) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(user) = user {
        request = request.header("x-remote-user", user);
    }
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, bytes, headers)
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(bytes)))
}

#[tokio::test]
async fn renders_reports_with_the_requested_template() {
    let app = app();
    let (status, body, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(record("t", "Succeeded")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let document = json_of(&body);
    assert_eq!(
        document["template"],
        json!({ "name": "generic", "builtin": true, "scope": "builtin" })
    );
    assert_eq!(document["schemaVersion"], 1);

    let (_, body, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "template": { "scope": "platform", "name": "custom" } }),
        )),
    )
    .await;
    let document = json_of(&body);
    assert_eq!(document["title"], "Custom t");
    assert_eq!(document["blocks"][0]["text"], "1 findings");

    // The server ignores template annotations; only the request chooses.
    let mut annotated = record("t", "Succeeded");
    annotated["plan"]["metadata"]["annotations"] =
        json!({ "inspection.nexus.kubesphere.io/report-template": "custom" });
    let (_, body, _) = call(&app, "POST", &api("/reports"), Some(annotated)).await;
    assert_eq!(json_of(&body)["template"]["name"], "generic");

    let (status, body, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "template": { "scope": "builtin", "name": "generic" } }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["template"]["name"], "generic");

    let (status, _, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "template": { "scope": "platform", "name": "nope" } }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn renders_running_and_failed_records() {
    let app = app();
    let mut down = record("down", "Running");
    down["results"] = json!([ { "cluster": "host", "error": "member cluster unreachable" } ]);
    let (status, body, _) = call(&app, "POST", &api("/reports"), Some(down)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["failedClusters"], json!(["host"]));
}

#[tokio::test]
async fn serves_the_api_under_the_base_path_without_authorization() {
    let app = app();
    let (status, _, _) = call(&app, "GET", &api("/templates"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(&app, "GET", "/api/v1/templates", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Records are no longer read by name.
    let (status, _, _) = call(&app, "GET", &api("/tasks/t/report"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(&app, "GET", "/healthz", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(&app, "GET", "/readyz", None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn rejects_bad_requests_with_json_errors() {
    let app = app();
    for body in [
        with(record("t", "Succeeded"), json!({ "tz": "Mars" })),
        with(record("t", "Succeeded"), json!({ "scope": "bogus" })),
        json!({ "results": [] }),
        // `results` is required, so the upstream `items` is not mistaken
        // for a record without clusters.
        json!({ "task": record("t", "Succeeded")["task"] }),
        json!({ "task": record("t", "Succeeded")["task"], "items": [] }),
        // A result serialized twice is a string, not an empty result.
        with(
            record("t", "Succeeded"),
            json!({ "results": [ { "cluster": "host", "result": "{\"spec\":{}}" } ] }),
        ),
    ] {
        let (status, response, _) = call(&app, "POST", &api("/reports"), Some(body.clone())).await;
        assert!(status.is_client_error(), "{body}: {status}");
        assert!(json_of(&response)["message"].is_string(), "{body}");
    }

    let request = Request::builder()
        .method("POST")
        .uri(api("/reports"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(json_of(&body)["message"].as_str().unwrap().contains("JSON"));
}

#[tokio::test]
async fn refuses_results_that_are_not_objects() {
    let app = app();
    let mut twice = record("t", "Succeeded");
    twice["results"][0]["result"] = json!(twice["results"][0]["result"].to_string());
    for (path, body) in [
        ("/reports", twice.clone()),
        ("/reports/export", with(twice, json!({ "name": "x" }))),
    ] {
        let (status, response, _) = call(&app, "POST", &api(path), Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        let message = json_of(&response)["message"].as_str().unwrap().to_owned();
        assert!(message.contains("InspectResult object"), "{message}");
    }
}

#[tokio::test]
async fn limits_the_request_body() {
    let app = app_with(Limits::default(), 1024);
    let mut large = record("t", "Succeeded");
    large["task"]["metadata"]["annotations"] = json!({ "padding": "x".repeat(2048) });
    let (status, _, _) = call(&app, "POST", &api("/reports"), Some(large)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn reports_renders_cut_short() {
    let app = app_with(
        Limits {
            timeout: std::time::Duration::ZERO,
            ..Limits::default()
        },
        1 << 20,
    );
    let (status, body, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(record("t", "Succeeded")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let document = json_of(&body);
    assert!(
        document["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|notice| notice["code"] == "renderTimeout"),
        "{document}"
    );
}

#[tokio::test]
async fn exports_finished_records_as_pdf() {
    let app = app();
    let export = |record: Value, name: &str| with(record, json!({ "name": name }));
    let (status, body, headers) = call(
        &app,
        "POST",
        &api("/reports/export"),
        Some(export(record("done", "Succeeded"), "巡检报告 - 2026-11-30")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/pdf");
    assert!(
        headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .contains("filename*=UTF-8''")
    );
    assert!(body.starts_with(b"%PDF"));

    let (status, _, _) = call(
        &app,
        "POST",
        &api("/reports/export"),
        Some(export(record("busy", "Running"), "x")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Clusters count as the report counts them: no result is a failure.
    for results in [
        json!([ { "cluster": "host", "error": "unreachable" } ]),
        json!([ { "cluster": "host" } ]),
        json!([]),
    ] {
        let mut down = record("down", "Succeeded");
        down["results"] = results;
        let (status, body, _) = call(
            &app,
            "POST",
            &api("/reports/export"),
            Some(export(down, "x")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            json_of(&body)["message"]
                .as_str()
                .unwrap()
                .contains("no cluster")
        );
    }

    // An empty error is no error, as in the report.
    let mut blank = record("done", "Succeeded");
    blank["results"][0]["error"] = json!("");
    let (status, body, _) = call(&app, "POST", &api("/reports"), Some(blank.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["failedClusters"], json!([]));
    let (status, body, _) = call(
        &app,
        "POST",
        &api("/reports/export"),
        Some(export(blank, "x")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with(b"%PDF"));

    let (status, _, _) = call(
        &app,
        "POST",
        &api("/reports/export"),
        Some(export(record("done", "Succeeded"), " ")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// An app exporting through `pdf`.
fn app_with_pdf(pdf: PdfClient) -> Router {
    let engine = Arc::new(Engine::new(Limits::default()));
    let registry = Arc::new(Registry::new(engine.clone(), 1 << 20).unwrap());
    registry.set_ready();
    let state = AppState {
        engine,
        registry,
        pdf: Arc::new(pdf),
        store: None,
        delivery_timeout: DELIVERY_TIMEOUT,
        tenants: None,
    };
    router(state, DEFAULT_BASE_PATH, 1 << 20)
}

/// A stand-in PDF renderer that answers every request with `status` and
/// `body`, serving on this test's runtime.
async fn fake_pdf_renderer(status: StatusCode, body: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/pdf",
        axum::routing::post(move || async move {
            (status, [(header::CONTENT_TYPE, "application/json")], body)
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn export_with(pdf: PdfClient) -> (StatusCode, Value) {
    let (status, body, _) = call(
        &app_with_pdf(pdf),
        "POST",
        &api("/reports/export"),
        Some(with(record("done", "Succeeded"), json!({ "name": "x" }))),
    )
    .await;
    (status, json_of(&body))
}

#[tokio::test]
async fn exports_fail_as_unavailable_when_the_pdf_renderer_is() {
    // Nothing listens on a port just released.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let (status, body) = export_with(PdfClient::new(&url, Duration::from_secs(5)).unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("cannot be reached")
    );

    // A renderer older than this service.
    let url = fake_pdf_renderer(
        StatusCode::UNPROCESSABLE_ENTITY,
        r#"{"code":"unsupportedVersion","message":"report document version 2 is not supported"}"#,
    )
    .await;
    let (status, body) = export_with(PdfClient::new(&url, Duration::from_secs(5)).unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let message = body["message"].as_str().unwrap();
    assert!(message.starts_with(&format!("the PDF renderer at {url}/pdf ")));
    assert!(
        message
            .ends_with(" does not accept the document: report document version 2 is not supported")
    );

    // Not the renderer answering, such as a proxy.
    let url = fake_pdf_renderer(StatusCode::BAD_GATEWAY, "upstream down").await;
    let (status, _) = export_with(PdfClient::new(&url, Duration::from_secs(5)).unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn exports_fail_as_before_when_the_pdf_renderer_refuses_the_document() {
    let url = fake_pdf_renderer(
        StatusCode::UNPROCESSABLE_ENTITY,
        r#"{"code":"invalidDocument","message":"the logo is not a readable png image"}"#,
    )
    .await;
    let (status, body) = export_with(PdfClient::new(&url, Duration::from_secs(5)).unwrap()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["message"],
        "the PDF renderer refused the document: the logo is not a readable png image"
    );

    // Its own failures, a panic in a compile included, are not
    // unavailability, and its message is passed on as it stands.
    for (code, message, expected) in [
        (
            "renderFailed",
            "cannot render the PDF: boom",
            "cannot render the PDF: boom",
        ),
        (
            "internal",
            "rendering the PDF failed: task panicked",
            "the PDF renderer refused the document: rendering the PDF failed: task panicked",
        ),
    ] {
        let body: &'static str = Box::leak(
            json!({ "code": code, "message": message })
                .to_string()
                .into_boxed_str(),
        );
        let url = fake_pdf_renderer(StatusCode::INTERNAL_SERVER_ERROR, body).await;
        let (status, body) =
            export_with(PdfClient::new(&url, Duration::from_secs(5)).unwrap()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{code}");
        assert_eq!(body["message"], expected, "{code}");
    }
}

#[test]
fn takes_only_http_urls_for_the_pdf_renderer() {
    let timeout = Duration::from_secs(1);
    assert!(PdfClient::new("http://report-pdf.ns.svc:8080/", timeout).is_ok());
    for url in ["https://report-pdf:8443", "report-pdf:8080", "http://", ""] {
        assert!(PdfClient::new(url, timeout).is_err(), "{url:?}");
    }
}

#[tokio::test]
async fn serves_contexts_templates_and_previews() {
    let app = app();

    let mut labeled = record("t", "Succeeded");
    labeled["task"]["spec"] = json!({});
    labeled["task"]["metadata"]["labels"] = json!({ PLAN_NAME_LABEL: "p-label" });
    labeled["plan"] = Value::Null;
    let (status, body, _) = call(&app, "POST", &api("/contexts"), Some(labeled)).await;
    assert_eq!(status, StatusCode::OK);
    let context = json_of(&body);
    assert_eq!(context["clusters"][0]["name"], "host");
    assert_eq!(context["findings"][0]["type"], "sysctl");
    assert_eq!(context["task"]["plan"], "p-label");
    assert_eq!(context["scope"], "platform");
    assert_eq!(context["timezone"], "+00:00");

    let (_, body, _) = call(
        &app,
        "POST",
        &api("/contexts"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "tz": "+08:00", "scope": "cluster" }),
        )),
    )
    .await;
    let context = json_of(&body);
    assert_eq!(context["timezone"], "+08:00");
    assert_eq!(context["scope"], "cluster");
    assert_eq!(context["plan"]["ruleGroups"], json!(["rules-a"]));

    let (_, body, _) = call(&app, "GET", &api("/templates"), None).await;
    let list = json_of(&body);
    let names: Vec<(&str, &str)> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["scope"].as_str().unwrap(),
                item["name"].as_str().unwrap(),
            )
        })
        .collect();
    // Built-in templates first, then by name.
    assert_eq!(names, [("builtin", "generic"), ("platform", "custom")]);
    let generic = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "generic")
        .unwrap();
    assert_eq!(generic["default"], true);
    assert_eq!(generic["status"], "ready");

    let (status, body, _) = call(&app, "GET", &api("/templates/custom"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["source"], CUSTOM);

    let (status, body, _) = call(
        &app,
        "POST",
        &api("/previews"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "source": "schemaVersion: 1\ndefaultLanguage: zh\ntitle: \"{{ oops\"\nblocks: []\n" }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_of(&body)["issues"][0]["path"], "title");

    let (status, body, _) = call(
        &app,
        "POST",
        &api("/previews"),
        Some(with(record("t", "Succeeded"), json!({ "source": CUSTOM }))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let document = json_of(&body);
    assert_eq!(document["template"]["name"], "preview");
    assert_eq!(document["title"], "Custom t");
}

#[tokio::test]
async fn creates_updates_and_deletes_templates() {
    let app = app();
    let source = CUSTOM.replace("Custom", "Mine");

    let (status, body, _) = call(
        &app,
        "POST",
        &api("/templates"),
        Some(json!({ "name": "mine", "source": source })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_of(&body);
    assert_eq!(created["name"], "mine");
    assert_eq!(created["builtin"], false);
    assert_eq!(created["status"], "ready");
    assert_eq!(created["source"], source.as_str());
    let version = created["version"].as_str().unwrap().to_owned();

    // The new template renders right away.
    let (status, body, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "template": { "scope": "platform", "name": "mine" } }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["title"], "Mine t");

    for (name, expected) in [
        ("mine", StatusCode::CONFLICT),
        ("generic", StatusCode::CONFLICT),
        ("Mine", StatusCode::BAD_REQUEST),
        ("a/b", StatusCode::BAD_REQUEST),
        ("v1.2", StatusCode::BAD_REQUEST),
        ("", StatusCode::BAD_REQUEST),
    ] {
        let (status, body, _) = call(
            &app,
            "POST",
            &api("/templates"),
            Some(json!({ "name": name, "source": CUSTOM })),
        )
        .await;
        assert_eq!(status, expected, "{name:?}");
        assert!(json_of(&body)["message"].is_string());
    }

    // Invalid templates are refused with their issues, and nothing is stored.
    let broken = "schemaVersion: 1\ndefaultLanguage: zh\ntitle: \"{{ oops\"\nblocks: []\n";
    let (status, body, _) = call(
        &app,
        "POST",
        &api("/templates"),
        Some(json!({ "name": "broken", "source": broken })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_of(&body)["issues"][0]["path"], "title");
    let (status, _, _) = call(&app, "GET", &api("/templates/broken"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body, _) = call(
        &app,
        "PUT",
        &api("/templates/mine"),
        Some(json!({ "source": broken, "version": version })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_of(&body)["issues"][0]["path"], "title");

    let updated_source = CUSTOM.replace("Custom", "Updated");
    let (status, body, _) = call(
        &app,
        "PUT",
        &api("/templates/mine"),
        Some(json!({ "source": updated_source, "version": version })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let updated = json_of(&body);
    assert_eq!(updated["source"], updated_source.as_str());
    assert_ne!(updated["version"], version.as_str());

    // An edit based on an older version is refused.
    let (status, _, _) = call(
        &app,
        "PUT",
        &api("/templates/mine"),
        Some(json!({ "source": CUSTOM, "version": version })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, body, _) = call(&app, "GET", &api("/templates/mine"), None).await;
    assert_eq!(json_of(&body)["source"], updated_source.as_str());

    let (status, _, _) = call(
        &app,
        "PUT",
        &api("/templates/mine"),
        Some(json!({ "source": CUSTOM, "versoin": "1" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    for (method, name, expected) in [
        ("PUT", "generic", StatusCode::CONFLICT),
        ("PUT", "missing", StatusCode::NOT_FOUND),
        ("DELETE", "generic", StatusCode::CONFLICT),
        ("DELETE", "missing", StatusCode::NOT_FOUND),
    ] {
        let body = (method == "PUT").then(|| json!({ "source": CUSTOM }));
        let (status, _, _) = call(&app, method, &api(&format!("/templates/{name}")), body).await;
        assert_eq!(status, expected, "{method} {name}");
    }

    let (status, body, _) = call(&app, "DELETE", &api("/templates/mine"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    let (status, _, _) = call(&app, "GET", &api("/templates/mine"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "template": { "scope": "platform", "name": "mine" } }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn records_who_created_and_changed_templates() {
    let app = app();
    let (status, body, _) = call_as(
        &app,
        Some("alice"),
        "POST",
        &api("/templates"),
        Some(json!({ "name": "mine", "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_of(&body);
    assert_eq!(
        (&created["createdBy"], &created["updatedBy"]),
        (&json!("alice"), &json!("alice"))
    );

    let (status, _, _) = call_as(
        &app,
        Some("bob"),
        "PUT",
        &api("/templates/mine"),
        Some(json!({ "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body, _) = call(&app, "GET", &api("/templates"), None).await;
    let list = json_of(&body);
    let item = |name: &str| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == name)
            .unwrap()
            .clone()
    };
    let mine = item("mine");
    assert_eq!(
        (&mine["createdBy"], &mine["updatedBy"]),
        (&json!("alice"), &json!("bob"))
    );
    // Built-ins have no one to name.
    let generic = item("generic");
    assert_eq!(
        (&generic["createdBy"], &generic["updatedBy"]),
        (&Value::Null, &Value::Null)
    );

    // A change without a user drops the record rather than keep bob's.
    let (_, body, _) = call(
        &app,
        "PUT",
        &api("/templates/mine"),
        Some(json!({ "source": CUSTOM })),
    )
    .await;
    let updated = json_of(&body);
    assert_eq!(
        (&updated["createdBy"], &updated["updatedBy"]),
        (&json!("alice"), &Value::Null)
    );
}

#[tokio::test]
async fn refuses_template_writes_without_a_store() {
    let app = app_with_store(Limits::default(), 1 << 20, |_| None);
    for (method, path, body) in [
        (
            "POST",
            "/templates",
            Some(json!({ "name": "mine", "source": CUSTOM })),
        ),
        (
            "PUT",
            "/templates/custom",
            Some(json!({ "source": CUSTOM })),
        ),
        ("DELETE", "/templates/custom", None),
        (
            "PUT",
            "/default-template",
            Some(json!({ "scope": "platform", "name": "custom" })),
        ),
        ("DELETE", "/default-template", None),
    ] {
        let (status, body, _) = call(&app, method, &api(path), body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {path}");
        assert_eq!(
            json_of(&body)["message"],
            "this server does not store report templates"
        );
    }
    let (status, _, _) = call(&app, "GET", &api("/templates/custom"), None).await;
    assert_eq!(status, StatusCode::OK);
}

fn app_watching(watch: Watch) -> Router {
    app_with_store(Limits::default(), 1 << 20, move |registry| {
        Some(Arc::new(MemoryStore::new(registry, watch)))
    })
}

#[tokio::test]
async fn writes_the_watch_has_not_delivered_are_accepted() {
    let engine = Arc::new(Engine::new(Limits::default()));
    let registry = Arc::new(Registry::new(engine.clone(), 1 << 20).unwrap());
    registry.apply(custom_template("7", CUSTOM));
    registry.set_ready();
    let state = AppState {
        engine,
        registry: registry.clone(),
        pdf: pdf_client(),
        store: Some(Arc::new(MemoryStore::new(registry, Watch::Stalled))),
        delivery_timeout: std::time::Duration::from_millis(20),
        tenants: None,
    };
    let app = router(state, DEFAULT_BASE_PATH, 1 << 20);

    // Stored, not in effect yet: 202 with what was stored.
    let (status, body, _) = call(
        &app,
        "POST",
        &api("/templates"),
        Some(json!({ "name": "mine", "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(json_of(&body)["name"], "mine");
    assert_eq!(version_of(&app, "mine").await, None);

    let (status, body, _) = call(
        &app,
        "PUT",
        &api("/templates/custom"),
        Some(json!({ "source": CUSTOM, "version": "7" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_ne!(json_of(&body)["version"], "7");
    assert_eq!(version_of(&app, "custom").await, Some(json!("7")));

    let (status, _, _) = call(
        &app,
        "PUT",
        &api("/default-template"),
        Some(json!({ "scope": "platform", "name": "custom" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _, _) = call(&app, "DELETE", &api("/default-template"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status, _, _) = call(&app, "DELETE", &api("/templates/custom"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

/// Version of template `name` the app has, `None` when it has none.
async fn version_of(app: &Router, name: &str) -> Option<Value> {
    let (status, body, _) = call(app, "GET", &api(&format!("/templates/{name}")), None).await;
    (status == StatusCode::OK).then(|| json_of(&body)["version"].clone())
}

#[tokio::test]
async fn writes_never_undo_later_changes() {
    let app = app_watching(Watch::ThenLaterChange);
    let source = CUSTOM.replace("Custom", "Mine");
    let (status, body, _) = call(
        &app,
        "PUT",
        &api("/templates/custom"),
        Some(json!({ "source": source })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The response describes the write; the app keeps the later change.
    assert_eq!(json_of(&body)["version"], "8");
    assert_eq!(json_of(&body)["source"], source.as_str());
    assert_eq!(version_of(&app, "custom").await, Some(json!("9")));

    // Created, then deleted by someone else before the response: it stays
    // deleted.
    let (status, _, _) = call(
        &app,
        "POST",
        &api("/templates"),
        Some(json!({ "name": "mine", "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(version_of(&app, "mine").await, None);

    // Deleted, then created again by someone else: the new one stays.
    let (status, _, _) = call(&app, "DELETE", &api("/templates/custom"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(version_of(&app, "custom").await, Some(json!("11")));
}

#[tokio::test]
async fn writes_answer_once_a_lagging_watch_delivered_them() {
    let app = app_watching(Watch::Lagging);
    let (status, _, _) = call(
        &app,
        "PUT",
        &api("/templates/custom"),
        Some(json!({ "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Not the older change the watch delivered first.
    assert_eq!(version_of(&app, "custom").await, Some(json!("8")));

    let (status, _, _) = call(
        &app,
        "POST",
        &api("/templates"),
        Some(json!({ "name": "mine", "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(version_of(&app, "mine").await, Some(json!("9")));

    let (status, _, _) = call(&app, "DELETE", &api("/templates/custom"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(version_of(&app, "custom").await, None);
}

#[tokio::test]
async fn writes_to_names_no_template_can_have_find_nothing() {
    let app = app();
    for name in ["a%2Fb", "foo%20bar", "..", "Custom"] {
        let path = api(&format!("/templates/{name}"));
        let (status, _, _) = call(&app, "PUT", &path, Some(json!({ "source": CUSTOM }))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "PUT {name}");
        let (status, _, _) = call(&app, "DELETE", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "DELETE {name}");
    }
}

/// The templates the list marks as default, and the default it reports
/// as set.
async fn defaults(app: &Router) -> (Vec<String>, Value) {
    let (_, body, _) = call(app, "GET", &api("/templates"), None).await;
    let list = json_of(&body);
    let names = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["default"] == true)
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect();
    (names, list["defaultTemplate"].clone())
}

async fn set_default(app: &Router, body: Value) -> StatusCode {
    call(app, "PUT", &api("/default-template"), Some(body))
        .await
        .0
}

/// Name of the template a report that names none renders with.
async fn report_template(app: &Router) -> Value {
    let (_, body, _) = call(
        app,
        "POST",
        &api("/reports"),
        Some(record("t", "Succeeded")),
    )
    .await;
    json_of(&body)["template"]["name"].clone()
}

#[tokio::test]
async fn sets_the_default_template() {
    let app = app();
    let (status, _, _) = call(
        &app,
        "POST",
        &api("/templates"),
        Some(json!({ "name": "mine", "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(report_template(&app).await, "generic");
    assert_eq!(defaults(&app).await, (vec!["generic".into()], Value::Null));

    let versions = (
        version_of(&app, "mine").await,
        version_of(&app, "custom").await,
    );
    let (status, _, _) = call_as(
        &app,
        Some("alice"),
        "PUT",
        &api("/default-template"),
        Some(json!({ "scope": "platform", "name": "custom" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        defaults(&app).await,
        (
            vec!["custom".into()],
            json!({ "scope": "platform", "name": "custom", "updatedBy": "alice" })
        )
    );
    assert_eq!(report_template(&app).await, "custom");

    assert_eq!(
        set_default(&app, json!({ "scope": "platform", "name": "mine" })).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        defaults(&app).await,
        (
            vec!["mine".into()],
            json!({ "scope": "platform", "name": "mine", "updatedBy": null })
        )
    );
    assert_eq!(report_template(&app).await, "mine");
    // The pointer moves; the templates stay as they were.
    assert_eq!(
        (
            version_of(&app, "mine").await,
            version_of(&app, "custom").await
        ),
        versions
    );

    assert_eq!(
        set_default(&app, json!({ "scope": "builtin", "name": "generic" })).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        defaults(&app).await,
        (
            vec!["generic".into()],
            json!({ "scope": "builtin", "name": "generic", "updatedBy": null })
        )
    );
    assert_eq!(report_template(&app).await, "generic");

    // Deleting the default falls back to generic; the pointer stays.
    set_default(&app, json!({ "scope": "platform", "name": "mine" })).await;
    let (status, _, _) = call(&app, "DELETE", &api("/templates/mine"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        defaults(&app).await,
        (
            vec!["generic".into()],
            json!({ "scope": "platform", "name": "mine", "updatedBy": null })
        )
    );
    assert_eq!(report_template(&app).await, "generic");
    set_default(&app, json!({ "scope": "builtin", "name": "generic" })).await;

    for (body, expected) in [
        (
            json!({ "scope": "platform", "name": "missing" }),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({ "scope": "platform", "name": "a/b" }),
            StatusCode::NOT_FOUND,
        ),
        (json!({}), StatusCode::UNPROCESSABLE_ENTITY),
        (
            json!({ "scope": "platform", "name": "mine", "version": "1" }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(set_default(&app, body.clone()).await, expected, "{body}");
    }
    assert_eq!(report_template(&app).await, "generic");
}

#[tokio::test]
async fn only_templates_that_load_can_be_the_default() {
    let app = app_with_store(Limits::default(), 1 << 20, |registry| {
        registry.apply(CustomSource {
            uid: Some("uid-broken".into()),
            ..CustomSource::platform("broken", Some("schemaVersion: 1\n".into()), "1")
        });
        Some(Arc::new(MemoryStore::new(registry, Watch::InOrder)))
    });
    assert_eq!(
        set_default(&app, json!({ "scope": "platform", "name": "broken" })).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(report_template(&app).await, "generic");
}

#[tokio::test]
async fn sets_the_default_once_a_lagging_watch_delivered_it() {
    let app = app_watching(Watch::Lagging);
    assert_eq!(
        set_default(&app, json!({ "scope": "platform", "name": "custom" })).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(report_template(&app).await, "custom");
    assert_eq!(
        set_default(&app, json!({ "scope": "builtin", "name": "generic" })).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(report_template(&app).await, "generic");
}

/// `path` on the route of `tenant`.
fn tenant_api(tenant: &str, path: &str) -> String {
    api(&format!(
        "/tenants/{tenant}/services/cluster-inspection{path}"
    ))
}

/// `path` on the route of `tenant`, or the platform's for none.
fn route(tenant: Option<&str>, path: &str) -> String {
    match tenant {
        Some(tenant) => tenant_api(tenant, path),
        None => api(path),
    }
}

/// A finished record of an inspection of `tenant`.
fn tenant_record(tenant: &str) -> Value {
    let mut record = record("t", "Succeeded");
    record["task"]["metadata"]["labels"] =
        json!({ "inspection.nexus.kubesphere.io/tenant": tenant });
    record
}

#[tokio::test]
async fn tenant_routes_take_only_the_tenants_records() {
    let app = app();
    let mut unlabelled = record("t", "Succeeded");
    let export = |record: Value| with(record, json!({ "name": "x" }));
    for path in ["/reports", "/contexts", "/reports/export"] {
        let body = |record: Value| {
            if path == "/reports/export" {
                export(record)
            } else {
                record
            }
        };
        let (status, _, _) = call(
            &app,
            "POST",
            &tenant_api("t1", path),
            Some(body(tenant_record("t1"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
        for record in [tenant_record("t2"), unlabelled.clone()] {
            let (status, response, _) =
                call(&app, "POST", &tenant_api("t1", path), Some(body(record))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(
                json_of(&response)["message"],
                "inspection record t does not belong to tenant t1"
            );
        }
        // The platform reads every tenant's records.
        let (status, _, _) = call(&app, "POST", &api(path), Some(body(tenant_record("t2")))).await;
        assert_eq!(status, StatusCode::OK, "{path}");
    }

    // Refused before anything else, even a bad name.
    let (status, _, _) = call(
        &app,
        "POST",
        &tenant_api("t1", "/reports/export"),
        Some(with(tenant_record("t2"), json!({ "name": " " }))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Refused before anything is said about the record.
    unlabelled["task"]["status"]["phase"] = json!("Running");
    let (status, _, _) = call(
        &app,
        "POST",
        &tenant_api("t1", "/reports/export"),
        Some(export(unlabelled)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let preview = with(tenant_record("t2"), json!({ "source": CUSTOM }));
    let (status, _, _) = call(&app, "POST", &tenant_api("t1", "/previews"), Some(preview)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let preview = with(tenant_record("t1"), json!({ "source": CUSTOM }));
    let (status, body, _) = call(&app, "POST", &tenant_api("t1", "/previews"), Some(preview)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["template"]["scope"], "tenant");
}

#[tokio::test]
async fn serves_tenant_routes_only_of_valid_tenants_and_the_service() {
    let app = app();
    for (path, expected) in [
        (
            "/tenants/t1/services/cluster-inspection/templates",
            StatusCode::OK,
        ),
        (
            "/tenants/a.b/services/cluster-inspection/templates",
            StatusCode::OK,
        ),
        (
            "/tenants/T1/services/cluster-inspection/templates",
            StatusCode::NOT_FOUND,
        ),
        (
            "/tenants/t1/services/platform-inspection/templates",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, _, _) = call(&app, "GET", &api(path), None).await;
        assert_eq!(status, expected, "{path}");
    }
    // Platform inspection serves no tenants.
    let app = app_with_pdf(pdf_client_owned());
    let (status, _, _) = call(&app, "GET", &tenant_api("t1", "/templates"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

fn pdf_client_owned() -> PdfClient {
    PdfClient::new(pdf_renderer_url(), Duration::from_secs(30)).unwrap()
}

/// `(scope, name)` of every template the route lists.
async fn listed(app: &Router, tenant: Option<&str>) -> Vec<(String, String)> {
    let (_, body, _) = call(app, "GET", &route(tenant, "/templates"), None).await;
    json_of(&body)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["scope"].as_str().unwrap().to_owned(),
                item["name"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(scope, name)| ((*scope).to_owned(), (*name).to_owned()))
        .collect()
}

async fn create(
    app: &Router,
    tenant: Option<&str>,
    name: &str,
    source: &str,
) -> (StatusCode, Value) {
    let (status, body, _) = call(
        app,
        "POST",
        &route(tenant, "/templates"),
        Some(json!({ "name": name, "source": source })),
    )
    .await;
    (status, json_of(&body))
}

#[tokio::test]
async fn keeps_tenant_templates_apart() {
    let app = app();
    let mine = CUSTOM.replace("Custom", "Mine");
    let (status, created) = create(&app, Some("t1"), "mine", &mine).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        (&created["scope"], &created["builtin"]),
        (&json!("tenant"), &json!(false))
    );
    // Names are unique only within a scope.
    assert_eq!(
        create(&app, Some("t2"), "mine", CUSTOM).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        create(&app, None, "mine", CUSTOM).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        create(&app, Some("t1"), "mine", CUSTOM).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        create(&app, Some("t1"), "generic", CUSTOM).await.0,
        StatusCode::CONFLICT
    );

    let builtin_and_platform = [
        ("builtin", "generic"),
        ("platform", "custom"),
        ("platform", "mine"),
    ];
    assert_eq!(listed(&app, None).await, pairs(&builtin_and_platform));
    let mut t1 = builtin_and_platform.to_vec();
    t1.push(("tenant", "mine"));
    assert_eq!(listed(&app, Some("t1")).await, pairs(&t1));

    // `/templates` on a tenant route are the tenant's own; the others are
    // read through `/platform-templates`.
    for (path, expected) in [
        (
            tenant_api("t1", "/templates/mine"),
            Some("Mine {{ task.name }}"),
        ),
        (tenant_api("t3", "/templates/mine"), None),
        (tenant_api("t1", "/templates/custom"), None),
        (tenant_api("t1", "/templates/generic"), None),
        (
            tenant_api("t1", "/platform-templates/custom"),
            Some("Custom {{ task.name }}"),
        ),
        (
            tenant_api("t1", "/platform-templates/mine"),
            Some("Custom {{ task.name }}"),
        ),
        (tenant_api("t1", "/platform-templates/missing"), None),
    ] {
        let (status, body, _) = call(&app, "GET", &path, None).await;
        match expected {
            Some(title) => {
                assert_eq!(status, StatusCode::OK, "{path}");
                assert!(
                    json_of(&body)["source"].as_str().unwrap().contains(title),
                    "{path}"
                );
            }
            None => assert_eq!(status, StatusCode::NOT_FOUND, "{path}"),
        }
    }
    let (status, body, _) = call(
        &app,
        "GET",
        &tenant_api("t1", "/platform-templates/generic"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["scope"], "builtin");
    let (status, _, _) = call(&app, "GET", &api("/platform-templates/generic"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "only tenant routes have it");

    // Reports name tenant templates only on their tenant's route.
    let named = |scope: &str| json!({ "template": { "scope": scope, "name": "mine" } });
    for (tenant, scope, expected) in [
        (Some("t1"), "tenant", Some("Mine t")),
        (Some("t1"), "platform", Some("Custom t")),
        (Some("t3"), "tenant", None),
        (None, "tenant", None),
    ] {
        let record = tenant.map_or_else(|| record("t", "Succeeded"), tenant_record);
        let (status, body, _) = call(
            &app,
            "POST",
            &route(tenant, "/reports"),
            Some(with(record, named(scope))),
        )
        .await;
        match expected {
            Some(title) => {
                assert_eq!(status, StatusCode::OK, "{tenant:?} {scope}");
                assert_eq!(json_of(&body)["title"], title);
                assert_eq!(json_of(&body)["template"]["scope"], scope);
            }
            None => assert!(status.is_client_error(), "{tenant:?} {scope}: {status}"),
        }
    }

    // A tenant writes only its own templates.
    for (method, name) in [("PUT", "custom"), ("DELETE", "custom"), ("PUT", "generic")] {
        let body = (method == "PUT").then(|| json!({ "source": CUSTOM }));
        let (status, _, _) = call(
            &app,
            method,
            &tenant_api("t1", &format!("/templates/{name}")),
            body,
        )
        .await;
        let expected = if name == "generic" {
            StatusCode::CONFLICT
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(status, expected, "{method} {name}");
    }
    let (status, body, _) = call(
        &app,
        "PUT",
        &tenant_api("t1", "/templates/mine"),
        Some(json!({ "source": CUSTOM.replace("Custom", "Edited") })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["scope"], "tenant");
    let (status, _, _) = call(&app, "DELETE", &tenant_api("t1", "/templates/mine"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(&app, "GET", &tenant_api("t2", "/templates/mine"), None).await;
    assert_eq!(status, StatusCode::OK, "other tenants keep theirs");
    let (status, _, _) = call(&app, "GET", &api("/templates/mine"), None).await;
    assert_eq!(status, StatusCode::OK, "the platform keeps its own");
}

#[tokio::test]
async fn limits_the_templates_of_each_tenant() {
    let app = app();
    for name in ["a", "b"] {
        assert_eq!(
            create(&app, Some("t1"), name, CUSTOM).await.0,
            StatusCode::CREATED
        );
    }
    let (status, body) = create(&app, Some("t1"), "c", CUSTOM).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["message"], "tenant t1 already has 2 report templates");
    // Other tenants and the platform have room of their own.
    assert_eq!(
        create(&app, Some("t2"), "c", CUSTOM).await.0,
        StatusCode::CREATED
    );
    for name in ["c", "d"] {
        assert_eq!(
            create(&app, None, name, CUSTOM).await.0,
            StatusCode::CREATED
        );
    }
    let (status, _, _) = call(&app, "DELETE", &tenant_api("t1", "/templates/a"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        create(&app, Some("t1"), "c", CUSTOM).await.0,
        StatusCode::CREATED
    );
}

/// `(scope, name)` of the template a report on the route of `tenant` that
/// names none renders with.
async fn default_of(app: &Router, tenant: Option<&str>) -> (Value, Value) {
    let record = tenant.map_or_else(|| record("t", "Succeeded"), tenant_record);
    let (status, body, _) = call(app, "POST", &route(tenant, "/reports"), Some(record)).await;
    assert_eq!(status, StatusCode::OK);
    let template = &json_of(&body)["template"];
    (template["scope"].clone(), template["name"].clone())
}

async fn set_default_on(app: &Router, tenant: Option<&str>, scope: &str, name: &str) -> StatusCode {
    call(
        app,
        "PUT",
        &route(tenant, "/default-template"),
        Some(json!({ "scope": scope, "name": name })),
    )
    .await
    .0
}

/// The default the route lists as set, and the item it marks default.
async fn listed_default(app: &Router, tenant: Option<&str>) -> (Value, (Value, Value)) {
    let (_, body, _) = call(app, "GET", &route(tenant, "/templates"), None).await;
    let list = json_of(&body);
    let marked: Vec<_> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["default"] == true)
        .map(|item| (item["scope"].clone(), item["name"].clone()))
        .collect();
    assert_eq!(marked.len(), 1);
    (list["defaultTemplate"].clone(), marked[0].clone())
}

#[tokio::test]
async fn tenants_set_defaults_of_their_own() {
    let app = app();
    assert_eq!(
        create(&app, Some("t1"), "mine", CUSTOM).await.0,
        StatusCode::CREATED
    );
    let at = |scope: &str, name: &str| (json!(scope), json!(name));

    // Without defaults of their own, tenants use the platform's.
    assert_eq!(
        set_default_on(&app, None, "platform", "custom").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(default_of(&app, Some("t1")).await, at("platform", "custom"));
    assert_eq!(
        listed_default(&app, Some("t1")).await,
        (Value::Null, at("platform", "custom"))
    );

    assert_eq!(
        set_default_on(&app, Some("t1"), "tenant", "mine").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(default_of(&app, Some("t1")).await, at("tenant", "mine"));
    assert_eq!(
        listed_default(&app, Some("t1")).await,
        (
            json!({ "scope": "tenant", "name": "mine", "updatedBy": null }),
            at("tenant", "mine")
        )
    );
    assert_eq!(default_of(&app, Some("t2")).await, at("platform", "custom"));
    assert_eq!(default_of(&app, None).await, at("platform", "custom"));

    for (tenant, scope, name, expected) in [
        (Some("t1"), "tenant", "missing", StatusCode::NOT_FOUND),
        (Some("t2"), "tenant", "mine", StatusCode::NOT_FOUND),
        (None, "tenant", "mine", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            set_default_on(&app, tenant, scope, name).await,
            expected,
            "{tenant:?} {scope} {name}"
        );
    }
    assert_eq!(
        set_default_on(&app, Some("t2"), "builtin", "generic").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(default_of(&app, Some("t2")).await, at("builtin", "generic"));

    // Deleting a tenant's default template falls back to the platform's.
    let (status, _, _) = call(&app, "DELETE", &tenant_api("t1", "/templates/mine"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(default_of(&app, Some("t1")).await, at("platform", "custom"));

    // So does removing the tenant's default, and the platform's falls
    // back to generic.
    let (status, _, _) = call(&app, "DELETE", &tenant_api("t2", "/default-template"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(default_of(&app, Some("t2")).await, at("platform", "custom"));
    assert_eq!(listed_default(&app, Some("t2")).await.0, Value::Null);
    let (status, _, _) = call(&app, "DELETE", &api("/default-template"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(default_of(&app, Some("t2")).await, at("builtin", "generic"));
    assert_eq!(default_of(&app, None).await, at("builtin", "generic"));
    // Removing a default that is not set changes nothing.
    let (status, _, _) = call(&app, "DELETE", &api("/default-template"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn removes_the_default_once_a_lagging_watch_delivered_it() {
    let app = app_watching(Watch::Lagging);
    assert_eq!(
        set_default_on(&app, None, "platform", "custom").await,
        StatusCode::NO_CONTENT
    );
    let (status, _, _) = call(&app, "DELETE", &api("/default-template"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(report_template(&app).await, "generic");
}
