//! The HTTP API end to end, with records submitted as the frontend does.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use futures::future::BoxFuture;
use http_body_util::BodyExt;
use inspection_report_server::{
    config::DEFAULT_BASE_PATH,
    engine::{Engine, Limits},
    error::{Error, Result},
    pdf::PdfRenderer,
    record::PLAN_NAME_LABEL,
    server::{AppState, router},
    template::{
        registry::{CustomSource, Registry},
        store::{TemplateStore, Updated},
    },
};
use serde_json::{Value, json};
use tower::ServiceExt;

const CUSTOM: &str = "schemaVersion: 1\ndefaultLanguage: zh\ntitle: \"Custom {{ task.name }}\"\nblocks:\n  - { kind: heading, text: \"{{ findings | length }} findings\" }\n";

/// `path` under the API base path.
fn api(path: &str) -> String {
    format!("{DEFAULT_BASE_PATH}{path}")
}

fn app() -> Router {
    app_with(Limits::default(), 1 << 20)
}

fn app_with(limits: Limits, max_body_bytes: usize) -> Router {
    app_with_store(limits, max_body_bytes, |_| {
        Some(Arc::new(MemoryStore::default()))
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
        pdf: Arc::new(PdfRenderer::new(&[], 1 << 20)),
        store,
    };
    router(state, DEFAULT_BASE_PATH, max_body_bytes)
}

/// The `custom` template at `version`, which every app starts with at 7.
fn custom_template(version: &str, source: &str) -> CustomSource {
    CustomSource {
        name: "custom".into(),
        source: Some(source.into()),
        version: version.into(),
        default_label: false,
    }
}

/// Templates in memory, as ConfigMaps would hold them, starting with the
/// `custom` template the registry has.
struct MemoryStore {
    templates: Mutex<BTreeMap<String, CustomSource>>,
    next_version: Mutex<u64>,
}

impl Default for MemoryStore {
    fn default() -> Self {
        let custom = custom_template("7", CUSTOM);
        Self {
            templates: Mutex::new(BTreeMap::from([("custom".to_owned(), custom)])),
            next_version: Mutex::new(8),
        }
    }
}

impl MemoryStore {
    fn version(&self) -> String {
        let mut next = self.next_version.lock().unwrap();
        *next += 1;
        (*next - 1).to_string()
    }
}

impl TemplateStore for MemoryStore {
    fn create(&self, name: String, source: String) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let mut templates = self.templates.lock().unwrap();
            if templates.contains_key(&name) {
                return Err(Error::TemplateExists { name });
            }
            let item = CustomSource {
                name: name.clone(),
                source: Some(source),
                version: self.version(),
                default_label: false,
            };
            templates.insert(name, item.clone());
            Ok(item)
        })
    }

    fn update(
        &self,
        name: String,
        source: String,
        version: Option<String>,
    ) -> BoxFuture<'_, Result<Updated>> {
        Box::pin(async move {
            let mut templates = self.templates.lock().unwrap();
            let Some(item) = templates.get_mut(&name) else {
                return Err(Error::TemplateNotFound { name });
            };
            if version.is_some_and(|version| version != item.version) {
                return Err(Error::TemplateConflict { name });
            }
            let replaced = std::mem::replace(&mut item.version, self.version());
            item.source = Some(source);
            Ok(Updated {
                item: item.clone(),
                replaced,
            })
        })
    }

    fn delete(&self, name: String) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            match self.templates.lock().unwrap().remove(&name) {
                Some(item) => Ok(item.version),
                None => Err(Error::TemplateNotFound { name }),
            }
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
    let request = Request::builder().method(method).uri(uri);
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
        json!({ "name": "generic", "builtin": true })
    );
    assert_eq!(document["schemaVersion"], 1);

    let (_, body, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "template": "custom" }),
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
            json!({ "template": "customized" }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["template"]["name"], "customized");

    let (status, _, _) = call(
        &app,
        "POST",
        &api("/reports"),
        Some(with(
            record("t", "Succeeded"),
            json!({ "template": "nope" }),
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
    let names: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["custom", "customized", "generic"]);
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
            json!({ "template": "mine" }),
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
        ("DELETE", "customized", StatusCode::CONFLICT),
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
            json!({ "template": "mine" }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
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

/// A store whose writes return after the watch delivered another version
/// of `custom`: a later one, as when two writes race, or, when `behind`, the
/// external change each write is based on, as when the watch lags.
struct RacingStore {
    registry: Arc<Registry>,
    behind: bool,
}

impl RacingStore {
    fn deliver(&self, version: &str) {
        let source = CUSTOM.replace("Custom", &format!("Version {version}"));
        self.registry.apply(custom_template(version, &source));
    }
}

impl TemplateStore for RacingStore {
    fn create(&self, name: String, _: String) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move { Err(Error::TemplateExists { name }) })
    }

    fn update(
        &self,
        _: String,
        source: String,
        _: Option<String>,
    ) -> BoxFuture<'_, Result<Updated>> {
        Box::pin(async move {
            // Based on version 8, which someone else wrote over 7.
            self.deliver(if self.behind { "8" } else { "10" });
            Ok(Updated {
                item: custom_template("9", &source),
                replaced: "8".into(),
            })
        })
    }

    fn delete(&self, _: String) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            // Deleted version 11; when not behind, created again as 12.
            self.deliver(if self.behind { "11" } else { "12" });
            Ok("11".into())
        })
    }
}

fn racing_app(behind: bool) -> Router {
    app_with_store(Limits::default(), 1 << 20, move |registry| {
        Some(Arc::new(RacingStore { registry, behind }))
    })
}

async fn custom_version(app: &Router) -> Option<Value> {
    let (status, body, _) = call(app, "GET", &api("/templates/custom"), None).await;
    (status == StatusCode::OK).then(|| json_of(&body)["version"].clone())
}

#[tokio::test]
async fn late_write_responses_do_not_undo_newer_versions() {
    let app = racing_app(false);
    let source = CUSTOM.replace("Custom", "Mine");
    let (status, body, _) = call(
        &app,
        "PUT",
        &api("/templates/custom"),
        Some(json!({ "source": source })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The response describes the write; the registry keeps the newer one.
    assert_eq!(json_of(&body)["version"], "9");
    assert_eq!(json_of(&body)["source"], source.as_str());
    assert_eq!(custom_version(&app).await, Some(json!("10")));

    let (status, _, _) = call(&app, "DELETE", &api("/templates/custom"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(custom_version(&app).await, Some(json!("12")));
}

#[tokio::test]
async fn writes_apply_over_the_version_they_replaced() {
    let app = racing_app(true);
    let (status, _, _) = call(
        &app,
        "PUT",
        &api("/templates/custom"),
        Some(json!({ "source": CUSTOM })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(custom_version(&app).await, Some(json!("9")));

    let (status, _, _) = call(&app, "DELETE", &api("/templates/custom"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(custom_version(&app).await, None);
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
