//! The PDF renderer's HTTP API: what it accepts and how it refuses.

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
};
use http::{Request, StatusCode, header};
use report_document::{
    PdfOptions, REPORT_DOCUMENT_VERSION, ReportBlock, ReportDocument, ReportText, TemplateRef,
    request::{PdfError, PdfRequest, error_codes},
};
use report_pdf::{
    render::PdfRenderer,
    server::{AppState, router},
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower::ServiceExt;

const MAX_BODY_BYTES: usize = 1 << 20;

fn app() -> Router {
    router(
        AppState {
            renderer: Arc::new(PdfRenderer::new(&[], 1 << 16)),
            permits: Arc::new(Semaphore::new(1)),
        },
        MAX_BODY_BYTES,
    )
}

fn document() -> ReportDocument {
    ReportDocument {
        schema_version: REPORT_DOCUMENT_VERSION,
        language: "zh".into(),
        title: "巡检报告".into(),
        subtitles: vec![],
        blocks: vec![ReportBlock::Heading {
            level: 1,
            text: "概览".into(),
            pdf_only: false,
        }],
        failed_clusters: vec![],
        notices: vec![],
        template: TemplateRef {
            name: "generic".into(),
            builtin: true,
            scope: report_document::TemplateScope::Builtin,
        },
        pdf: PdfOptions {
            paper: "a4".into(),
            ..Default::default()
        },
    }
}

fn request(document: ReportDocument) -> Value {
    serde_json::to_value(PdfRequest {
        name: "巡检报告 - 2026-12-04".into(),
        document,
    })
    .unwrap()
}

async fn post(body: impl Into<Body>) -> (StatusCode, Option<String>, Vec<u8>) {
    let response = app()
        .oneshot(
            Request::post("/pdf")
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.into())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, content_type, body.to_vec())
}

/// Posts `body` and returns the status and code of the refusal.
async fn refusal(body: impl Into<Body>) -> (StatusCode, String) {
    let (status, _, body) = post(body).await;
    let error: PdfError = serde_json::from_slice(&body).unwrap();
    (status, error.code)
}

#[tokio::test]
async fn renders_a_document() {
    let (status, content_type, body) = post(request(document()).to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/pdf"));
    assert!(body.starts_with(b"%PDF"));
}

#[tokio::test]
async fn refuses_versions_it_does_not_know_before_reading_the_document() {
    // A later version may not parse as this one; the caller still learns
    // that the versions differ.
    let body = json!({
        "name": "x",
        "document": { "schemaVersion": REPORT_DOCUMENT_VERSION + 1, "shape": "unknown" },
    });
    assert_eq!(
        refusal(body.to_string()).await,
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            error_codes::UNSUPPORTED_VERSION.into()
        )
    );
}

#[tokio::test]
async fn refuses_bodies_it_cannot_read() {
    let invalid = (StatusCode::BAD_REQUEST, error_codes::INVALID_REQUEST.into());
    assert_eq!(refusal("not json").await, invalid);
    assert_eq!(refusal(json!({ "name": "x" }).to_string()).await, invalid);
    let mut body = request(document());
    body["document"]["blocks"] = json!("not blocks");
    assert_eq!(refusal(body.to_string()).await, invalid);
    let (status, code) = refusal(vec![b' '; MAX_BODY_BYTES + 1]).await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, error_codes::INVALID_REQUEST)
    );
}

#[tokio::test]
async fn checks_the_name_and_pdf_options() {
    let invalid = (
        StatusCode::UNPROCESSABLE_ENTITY,
        error_codes::INVALID_DOCUMENT.into(),
    );
    let mut body = request(document());
    body["name"] = json!(" ");
    assert_eq!(refusal(body.to_string()).await, invalid);

    let mut paper = document();
    paper.pdf.paper = "letter".into();
    assert_eq!(refusal(request(paper).to_string()).await, invalid);

    // Checked as on save: a logo over the pixel budget is refused.
    let mut logo = document();
    logo.pdf.logo = Some(format!(
        "data:image/svg+xml;base64,{}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="10000" height="10000"><feFlood flood-color="red"/></filter><g filter="url(#f)"><rect width="10" height="10"/></g></svg>"#,
        )
    ));
    assert_eq!(refusal(request(logo).to_string()).await, invalid);
}

#[tokio::test]
async fn answers_the_probes() {
    for path in ["/healthz", "/readyz"] {
        let response = app()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn keeps_a_compile_counted_after_its_caller_gives_up() {
    // A document large enough that its compile outlasts the checks below.
    let mut large = document();
    large.blocks = vec![ReportBlock::Table {
        level: 1,
        table: report_document::ReportTable {
            title: None,
            columns: vec!["名称".into(), "值".into()],
            rows: (0..3000)
                .map(|row| vec![ReportText::Plain(format!("row {row}")), "value".into()])
                .collect(),
            empty_text: "-".into(),
        },
        pdf_only: false,
    }];
    let permits = Arc::new(Semaphore::new(1));
    let app = router(
        AppState {
            renderer: Arc::new(PdfRenderer::new(&[], 1 << 16)),
            permits: permits.clone(),
        },
        16 << 20,
    );
    let body = request(large).to_string();
    let call = tokio::spawn(async move {
        app.oneshot(
            Request::post("/pdf")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    });
    while permits.available_permits() > 0 {
        tokio::task::yield_now().await;
    }
    // The caller gives up, as the template service does on its timeout.
    call.abort();
    let _ = call.await;
    assert_eq!(
        permits.available_permits(),
        0,
        "the compile still runs, so it still holds its permit"
    );
    // The permit comes back once the compile ends.
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        while permits.available_permits() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the compile ends and frees its permit");
}
