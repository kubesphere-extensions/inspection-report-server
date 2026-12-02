//! The HTTP API end to end, with records submitted as the frontend does.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use inspection_report_server::{
    config::DEFAULT_BASE_PATH,
    engine::{Engine, Limits},
    pdf::PdfRenderer,
    record::PLAN_NAME_LABEL,
    server::{AppState, router},
    template::registry::{CustomSource, Registry},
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
    let engine = Arc::new(Engine::new(limits));
    let registry = Arc::new(Registry::new(engine.clone(), 1 << 20).unwrap());
    registry.apply(CustomSource {
        name: "custom".into(),
        source: Some(CUSTOM.into()),
        version: "7".into(),
        default_label: false,
    });
    registry.set_ready();
    let state = AppState {
        engine,
        registry,
        pdf: Arc::new(PdfRenderer::new(&[], 1 << 20)),
    };
    router(state, DEFAULT_BASE_PATH, max_body_bytes)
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
