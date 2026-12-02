use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use futures::future::BoxFuture;
use http_body_util::BodyExt;
use inspection_report_server::{
    cache::ReportCache,
    config::DEFAULT_BASE_PATH,
    engine::{Engine, Limits},
    error::{Error, Result},
    nexus::{
        ClusterResultDto, InspectionSource, ObjectMeta, PLAN_NAME_LABEL, PlanDto,
        REPORT_TEMPLATE_ANNOTATION, ScopeParams, TaskDto, TaskSpec, TaskStatus,
    },
    pdf::PdfRenderer,
    server::{AppState, router},
    template::registry::{CustomSource, Registry},
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Default)]
struct Fake {
    tasks: HashMap<String, TaskDto>,
    plans: Mutex<HashMap<String, PlanDto>>,
    /// Results of a record other than the one healthy `host` cluster.
    results: HashMap<String, Vec<ClusterResultDto>>,
    result_reads: AtomicUsize,
}

impl Fake {
    fn with_task(mut self, name: &str, plan: &str, phase: &str) -> Self {
        self.tasks.insert(
            name.into(),
            TaskDto {
                metadata: ObjectMeta {
                    name: name.into(),
                    uid: Some(format!("uid-{name}")),
                    ..Default::default()
                },
                spec: Some(TaskSpec {
                    plan: Some(plan.into()),
                    ..Default::default()
                }),
                status: Some(TaskStatus {
                    phase: Some(phase.into()),
                    start_time: Some("2026-11-30T08:00:00Z".into()),
                    completion_time: None,
                }),
            },
        );
        self
    }

    fn with_plan(mut self, name: &str, template: Option<&str>) -> Self {
        let mut metadata = ObjectMeta {
            name: name.into(),
            ..Default::default()
        };
        if let Some(template) = template {
            metadata
                .annotations
                .insert(REPORT_TEMPLATE_ANNOTATION.into(), template.into());
        }
        self.plans.get_mut().unwrap().insert(
            name.into(),
            PlanDto {
                metadata,
                spec: json!({}),
            },
        );
        self
    }

    /// A record whose clusters all failed to report.
    fn failing(mut self, task: &str) -> Self {
        self.results.insert(
            task.into(),
            vec![ClusterResultDto {
                cluster: "host".into(),
                error: Some("member cluster unreachable".into()),
                ..Default::default()
            }],
        );
        self
    }
}

impl InspectionSource for Fake {
    fn task<'a>(
        &'a self,
        auth: &'a str,
        _: &'a ScopeParams,
        name: &'a str,
    ) -> BoxFuture<'a, Result<TaskDto>> {
        Box::pin(async move {
            if auth == "Bearer denied" {
                return Err(Error::upstream(403, "forbidden by the inspection API"));
            }
            self.tasks
                .get(name)
                .cloned()
                .ok_or_else(|| Error::upstream(404, format!("task {name} not found")))
        })
    }

    fn plan<'a>(
        &'a self,
        _: &'a str,
        _: &'a ScopeParams,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<PlanDto>>> {
        Box::pin(async move { Ok(self.plans.lock().unwrap().get(name).cloned()) })
    }

    fn results<'a>(
        &'a self,
        _: &'a str,
        _: &'a ScopeParams,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ClusterResultDto>>> {
        Box::pin(async move {
            self.result_reads.fetch_add(1, Ordering::SeqCst);
            if let Some(results) = self.results.get(name) {
                return Ok(results.clone());
            }
            Ok(vec![ClusterResultDto {
                cluster: "host".into(),
                result: Some(json!({
                    "spec": {
                        "inspectRuleTotal": { "sysctl": 1 },
                        "sysctlResult": [ { "name": "vm.swappiness", "nodeName": "n1", "value": "60", "assert": true } ]
                    }
                })),
                ..Default::default()
            }])
        })
    }
}

const CUSTOM: &str = "schemaVersion: 1\ndefaultLanguage: zh\ntitle: \"Custom {{ task.name }}\"\nblocks:\n  - { kind: heading, text: \"{{ findings | length }} findings\" }\n";

/// `path` under the API base path.
fn api(path: &str) -> String {
    format!("{DEFAULT_BASE_PATH}{path}")
}

fn app(fake: Fake) -> (Router, Arc<Fake>) {
    app_with(fake, Limits::default())
}

fn app_with(fake: Fake, limits: Limits) -> (Router, Arc<Fake>) {
    let fake = Arc::new(fake);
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
        source: fake.clone(),
        cache: ReportCache::new(16),
        pdf: Arc::new(PdfRenderer::new(&[], 1 << 20)),
    };
    (router(state, DEFAULT_BASE_PATH), fake)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Vec<u8>, http::HeaderMap) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(auth) = auth {
        request = request.header(header::AUTHORIZATION, auth);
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

const AUTH: Option<&str> = Some("Bearer token");

#[tokio::test]
async fn renders_reports_with_the_selected_template() {
    let fake = Fake::default()
        .with_task("plain", "p-none", "Succeeded")
        .with_plan("p-none", None)
        .with_task("chosen", "p-custom", "Succeeded")
        .with_plan("p-custom", Some("custom"))
        .with_task("gone", "p-gone", "Succeeded")
        .with_plan("p-gone", Some("deleted"));
    let (app, _) = app(fake);

    let (status, body, _) = call(
        &app,
        "GET",
        &api("/tasks/plain/report?scope=platform&lang=zh"),
        AUTH,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let document = json_of(&body);
    assert_eq!(
        document["template"],
        json!({ "name": "generic", "builtin": true })
    );
    assert_eq!(document["schemaVersion"], 1);

    let (_, body, _) = call(&app, "GET", &api("/tasks/chosen/report"), AUTH, None).await;
    let document = json_of(&body);
    assert_eq!(document["title"], "Custom chosen");
    assert_eq!(document["blocks"][0]["text"], "1 findings");

    let (_, body, _) = call(&app, "GET", &api("/tasks/gone/report?lang=en"), AUTH, None).await;
    let document = json_of(&body);
    assert_eq!(document["template"]["name"], "generic");
    assert_eq!(document["notices"][0]["code"], "templateNotFound");

    let (status, body, _) = call(
        &app,
        "GET",
        &api("/tasks/plain/report?template=customized"),
        AUTH,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["template"]["name"], "customized");

    let (status, _, _) = call(
        &app,
        "GET",
        &api("/tasks/plain/report?template=nope"),
        AUTH,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn serves_the_api_under_the_base_path() {
    let (app, _) = app(Fake::default());
    let (status, _, _) = call(&app, "GET", &api("/templates"), AUTH, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(&app, "GET", "/api/v1/templates", AUTH, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(&app, "GET", "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn passes_on_authorization_and_errors() {
    let (app, _) = app(Fake::default().with_task("t", "p", "Succeeded"));
    let (status, _, _) = call(&app, "GET", &api("/tasks/t/report"), None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body, _) = call(
        &app,
        "GET",
        &api("/tasks/t/report"),
        Some("Bearer denied"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json_of(&body)["message"], "forbidden by the inspection API");

    let (status, _, _) = call(&app, "GET", &api("/tasks/missing/report"), AUTH, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = call(
        &app,
        "GET",
        &api("/tasks/t/report?scope=cluster&tenant=a"),
        AUTH,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = call(&app, "GET", &api("/tasks/t/report?tz=Mars"), AUTH, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn caches_finished_records_only() {
    let fake = Fake::default()
        .with_task("done", "p", "Succeeded")
        .with_task("busy", "p", "Running");
    let (app, fake) = app(fake);
    for _ in 0..2 {
        call(&app, "GET", &api("/tasks/done/report"), AUTH, None).await;
        call(&app, "GET", &api("/tasks/busy/report"), AUTH, None).await;
    }
    // One read for the finished record, two for the running one.
    assert_eq!(fake.result_reads.load(Ordering::SeqCst), 3);
    // Another language is another report.
    call(&app, "GET", &api("/tasks/done/report?lang=en"), AUTH, None).await;
    assert_eq!(fake.result_reads.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn reads_again_after_a_failure_or_a_change_of_plan() {
    let fake = Fake::default()
        .with_task("done", "p", "Succeeded")
        .with_plan("p", None)
        .with_task("down", "p", "Succeeded")
        .failing("down");
    let (app, fake) = app(fake);
    let reads = || fake.result_reads.load(Ordering::SeqCst);

    // A cluster that failed may report next time, so the report is not kept.
    for _ in 0..2 {
        let (status, body, _) = call(&app, "GET", &api("/tasks/down/report"), AUTH, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&body)["failedClusters"], json!(["host"]));
    }
    assert_eq!(reads(), 2);

    call(&app, "GET", &api("/tasks/done/report"), AUTH, None).await;
    call(&app, "GET", &api("/tasks/done/report"), AUTH, None).await;
    assert_eq!(reads(), 3);
    // Templates read the inspection task, so a changed task is a new report.
    fake.plans
        .lock()
        .unwrap()
        .get_mut("p")
        .unwrap()
        .metadata
        .resource_version = Some("2".into());
    call(&app, "GET", &api("/tasks/done/report"), AUTH, None).await;
    assert_eq!(reads(), 4);
}

#[tokio::test]
async fn does_not_cache_reports_cut_short() {
    let (app, fake) = app_with(
        Fake::default().with_task("done", "p", "Succeeded"),
        Limits {
            timeout: std::time::Duration::ZERO,
            ..Limits::default()
        },
    );
    for _ in 0..2 {
        let (status, body, _) = call(&app, "GET", &api("/tasks/done/report"), AUTH, None).await;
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
    assert_eq!(fake.result_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn finds_the_inspection_task_by_label() {
    let mut fake = Fake::default().with_plan("p-custom", Some("custom"));
    let mut task = TaskDto {
        metadata: ObjectMeta {
            name: "labeled".into(),
            ..Default::default()
        },
        status: Some(TaskStatus {
            phase: Some("Succeeded".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    task.metadata
        .labels
        .insert(PLAN_NAME_LABEL.into(), "p-custom".into());
    fake.tasks.insert("labeled".into(), task);
    let (app, _) = app(fake);
    let (_, body, _) = call(&app, "GET", &api("/tasks/labeled/report"), AUTH, None).await;
    let document = json_of(&body);
    assert_eq!(document["template"]["name"], "custom");
    assert_eq!(document["title"], "Custom labeled");
}

#[tokio::test]
async fn exports_finished_records_as_pdf() {
    let fake = Fake::default()
        .with_task("done", "p", "Succeeded")
        .with_task("busy", "p", "Running")
        .with_task("down", "p", "Succeeded")
        .failing("down");
    let (app, fake) = app(fake);
    let (status, body, headers) = call(
        &app,
        "POST",
        &api("/tasks/done/report/export"),
        AUTH,
        Some(json!({ "name": "巡检报告 - 2026-11-30" })),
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
        &api("/tasks/busy/report/export"),
        AUTH,
        Some(json!({ "name": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // The running record is refused before its results are read.
    assert_eq!(fake.result_reads.load(Ordering::SeqCst), 1);

    let (status, body, _) = call(
        &app,
        "POST",
        &api("/tasks/down/report/export"),
        AUTH,
        Some(json!({ "name": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        json_of(&body)["message"]
            .as_str()
            .unwrap()
            .contains("no cluster")
    );

    let (status, _, _) = call(
        &app,
        "POST",
        &api("/tasks/done/report/export"),
        AUTH,
        Some(json!({ "name": " " })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn serves_context_templates_and_previews() {
    let (app, _) = app(Fake::default().with_task("t", "p", "Succeeded"));

    let (status, body, _) = call(&app, "GET", &api("/tasks/t/context"), AUTH, None).await;
    assert_eq!(status, StatusCode::OK);
    let context = json_of(&body);
    assert_eq!(context["clusters"][0]["name"], "host");
    assert_eq!(context["findings"][0]["type"], "sysctl");

    let (_, body, _) = call(&app, "GET", &api("/templates"), AUTH, None).await;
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

    let (status, body, _) = call(&app, "GET", &api("/templates/custom"), AUTH, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["source"], CUSTOM);

    let (status, body, _) = call(
        &app,
        "POST",
        &api("/previews"),
        AUTH,
        Some(json!({ "template": "schemaVersion: 1\ndefaultLanguage: zh\ntitle: \"{{ oops\"\nblocks: []\n", "task": "t" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_of(&body)["issues"][0]["path"], "title");

    let (status, body, _) = call(
        &app,
        "POST",
        &api("/previews"),
        AUTH,
        Some(json!({ "template": CUSTOM, "task": "t" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let document = json_of(&body);
    assert_eq!(document["template"]["name"], "preview");
    assert_eq!(document["title"], "Custom t");

    assert_eq!(context["timezone"], "+00:00");
    let (_, body, _) = call(
        &app,
        "GET",
        &api("/tasks/t/context?tz=%2B08:00"),
        AUTH,
        None,
    )
    .await;
    assert_eq!(json_of(&body)["timezone"], "+08:00");

    // Requests that cannot be read fail with a JSON message too.
    let request = Request::builder()
        .method("POST")
        .uri(api("/previews"))
        .header(header::AUTHORIZATION, "Bearer token")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(json_of(&body)["message"].as_str().unwrap().contains("JSON"));
    let (status, body, _) =
        call(&app, "GET", &api("/tasks/t/report?scope=bogus"), AUTH, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(json_of(&body)["message"].is_string());

    let (status, _, _) = call(&app, "GET", "/readyz", None, None).await;
    assert_eq!(status, StatusCode::OK);
}
