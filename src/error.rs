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
    #[snafu(display("missing Authorization header"))]
    MissingAuth,

    #[snafu(display("{message}"))]
    BadRequest { message: String },

    /// The query or body of a request could not be read.
    #[snafu(display("{message}"))]
    InvalidRequest { status: u16, message: String },

    #[snafu(display("report template {name} not found"))]
    TemplateNotFound { name: String },

    #[snafu(display("report template {name} is read-only"))]
    TemplateReadOnly { name: String },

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

    /// The inspection API answered with an error, or could not be reached.
    #[snafu(display("{message}"))]
    Upstream { status: u16, message: String },

    #[snafu(display("rendering the report took too long"))]
    RenderTimeout,

    #[snafu(display("cannot render the PDF: {message}"))]
    Pdf { message: String },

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

    pub fn upstream(status: u16, message: impl Into<String>) -> Self {
        Error::Upstream {
            status,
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
            Error::MissingAuth => StatusCode::UNAUTHORIZED,
            Error::BadRequest { .. } | Error::InvalidTemplate { .. } => StatusCode::BAD_REQUEST,
            Error::InvalidRequest { status, .. } => {
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_REQUEST)
            }
            Error::TemplateNotFound { .. } => StatusCode::NOT_FOUND,
            Error::TemplateReadOnly { .. }
            | Error::NotFinished { .. }
            | Error::NothingToExport { .. } => StatusCode::CONFLICT,
            // Pass on what the inspection API decided, such as 403, 404 or 503.
            Error::Upstream { status, .. } => {
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY)
            }
            Error::RenderTimeout => StatusCode::UNPROCESSABLE_ENTITY,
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
