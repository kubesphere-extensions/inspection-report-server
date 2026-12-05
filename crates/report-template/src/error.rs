use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use snafu::Snafu;

/// A problem found in a template, with where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TemplateIssue {
    /// Position in the template, such as `blocks[2].columns[0].value`.
    pub path: String,
    pub message: String,
}

#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum Error {
    #[snafu(display("{message}"))]
    BadRequest { message: String },

    /// The query or body of a request could not be read.
    #[snafu(display("{message}"))]
    InvalidRequest { status: u16, message: String },

    #[snafu(display("report template {name} not found"))]
    TemplateNotFound { name: String },

    #[snafu(display("report template {name} is read-only"))]
    TemplateReadOnly { name: String },

    #[snafu(display("report template {name} already exists"))]
    TemplateExists { name: String },

    /// The template changed since the version a write was based on.
    #[snafu(display("report template {name} has changed; reload it and try again"))]
    TemplateConflict { name: String },

    /// Someone else changed the default pointer since it was read.
    #[snafu(display("the default report template has changed; reload it and try again"))]
    DefaultConflict,

    /// A tenant has as many templates as it may.
    #[snafu(display("tenant {tenant} already has {limit} report templates"))]
    TemplateQuota { tenant: String, limit: usize },

    #[snafu(display("tenant {tenant} not found"))]
    TenantNotFound { tenant: String },

    /// A tenant route was asked about a record of another tenant, or of
    /// none.
    #[snafu(display("inspection record {name} does not belong to tenant {tenant}"))]
    OtherTenant { name: String, tenant: String },

    /// The server has nowhere to write templates, as when it reads them
    /// from a directory.
    #[snafu(display("this server does not store report templates"))]
    NoTemplateStore,

    #[snafu(display("invalid report template: {message}"))]
    InvalidTemplate {
        message: String,
        issues: Vec<TemplateIssue>,
    },

    #[snafu(display("inspection record {name} has not finished"))]
    NotFinished { name: String },

    /// No cluster's results could be read, so a PDF would be empty.
    #[snafu(display("no cluster of inspection record {name} has results to export"))]
    NothingToExport { name: String },

    #[snafu(display("rendering the report took too long"))]
    RenderTimeout,

    /// The PDF renderer failed or refused the document; the message says
    /// which.
    #[snafu(display("{message}"))]
    Pdf { message: String },

    /// The PDF renderer cannot be reached or does not accept the document.
    #[snafu(display("{message}"))]
    PdfUnavailable { message: String },

    #[snafu(display("cannot read the configuration: {source}"))]
    Config { source: Box<figment::Error> },

    #[snafu(display("{message}"))]
    Internal { message: String },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Error::BadRequest {
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Error::Internal {
            message: message.into(),
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Error::BadRequest { .. } | Error::InvalidTemplate { .. } => StatusCode::BAD_REQUEST,
            Error::InvalidRequest { status, .. } => {
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_REQUEST)
            }
            Error::TemplateNotFound { .. } | Error::TenantNotFound { .. } => StatusCode::NOT_FOUND,
            Error::OtherTenant { .. } => StatusCode::FORBIDDEN,
            Error::TemplateReadOnly { .. }
            | Error::TemplateExists { .. }
            | Error::TemplateConflict { .. }
            | Error::DefaultConflict
            | Error::TemplateQuota { .. }
            | Error::NoTemplateStore
            | Error::NotFinished { .. }
            | Error::NothingToExport { .. } => StatusCode::CONFLICT,
            Error::RenderTimeout => StatusCode::UNPROCESSABLE_ENTITY,
            Error::PdfUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Error::Pdf { .. } | Error::Config { .. } | Error::Internal { .. } => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    issues: Option<&'a [TemplateIssue]>,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = self.status();
        if status.is_server_error() {
            tracing::error!(error = %self, "request failed");
        }
        let issues = match &self {
            Error::InvalidTemplate { issues, .. } => Some(issues.as_slice()),
            _ => None,
        };
        let body = ErrorBody {
            message: self.to_string(),
            issues,
        };
        (status, Json(body)).into_response()
    }
}
