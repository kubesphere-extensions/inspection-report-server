//! Client of the PDF renderer, deployed once with Nexus: exporting a report
//! sends its document there, so this service carries no Typst or fonts.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode, Uri, header};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use report_document::request::{PdfError, PdfRequest, error_codes};

use crate::error::{Error, Result};

pub struct PdfClient {
    /// `POST` endpoint of the renderer, such as
    /// `http://report-pdf.kubesphere-nexus-system.svc:8080/pdf`.
    endpoint: Uri,
    timeout: Duration,
    client: Client<HttpConnector, Full<Bytes>>,
}

impl PdfClient {
    /// A client of the renderer at `url`, an `http://` URL: the renderer is
    /// reached in the cluster and speaks plain HTTP.
    pub fn new(url: &str, timeout: Duration) -> Result<Self> {
        let endpoint: Uri = format!("{}/pdf", url.trim_end_matches('/'))
            .parse()
            .ok()
            .filter(|uri: &Uri| uri.scheme_str() == Some("http") && uri.host().is_some())
            .ok_or_else(|| Error::internal(format!("pdf.url must be an http:// URL: {url:?}")))?;
        Ok(Self {
            endpoint,
            timeout,
            client: Client::builder(TokioExecutor::new()).build_http(),
        })
    }

    /// Renders a document. A renderer that cannot be reached, times out or
    /// does not accept the document's version is unavailable (503), as the
    /// export cannot succeed until it is fixed; any other failure it
    /// reports fails the export (500) as rendering did in process.
    pub async fn render(&self, request: &PdfRequest) -> Result<Vec<u8>> {
        let body = serde_json::to_vec(request)
            .map_err(|error| Error::internal(format!("cannot encode the document: {error}")))?;
        let request = Request::builder()
            .method(Method::POST)
            .uri(self.endpoint.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| Error::internal(format!("cannot build the request: {error}")))?;
        let unavailable = |message: String| Error::PdfUnavailable {
            message: format!("the PDF renderer at {} {message}", self.endpoint),
        };
        let exchange = async {
            let response = self
                .client
                .request(request)
                .await
                .map_err(|error| unavailable(format!("cannot be reached: {error}")))?;
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .map_err(|error| unavailable(format!("broke off its answer: {error}")))?
                .to_bytes();
            Ok::<_, Error>((status, body))
        };
        let (status, body) = tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| unavailable(format!("took longer than {:?}", self.timeout)))??;
        if status == StatusCode::OK {
            return Ok(body.to_vec());
        }
        let Ok(error) = serde_json::from_slice::<PdfError>(&body) else {
            // Not the renderer's answer, such as a proxy's or a 503.
            return Err(unavailable(format!("answered {status}")));
        };
        Err(match error.code.as_str() {
            error_codes::UNSUPPORTED_VERSION => {
                unavailable(format!("does not accept the document: {}", error.message))
            }
            // Its message already says the PDF could not be rendered.
            error_codes::RENDER_FAILED => Error::Pdf {
                message: error.message,
            },
            _ => Error::Pdf {
                message: format!("the PDF renderer refused the document: {}", error.message),
            },
        })
    }
}
