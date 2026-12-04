use std::fmt;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use report_document::request::{PdfError, error_codes};

/// Why a request failed; answered as a [`PdfError`] whose code tells
/// callers apart the failures they handle differently.
#[derive(Debug)]
pub enum Error {
    /// The body could not be read.
    InvalidRequest {
        status: StatusCode,
        message: String,
    },
    /// The document's `schemaVersion` is not one this renderer accepts.
    UnsupportedVersion {
        version: u64,
    },
    /// The document or name breaks a rule of the contract, such as an
    /// unknown paper or a logo over its budget.
    InvalidDocument {
        message: String,
    },
    /// Typst failed to compile or export the document.
    Render {
        message: String,
    },
    Internal {
        message: String,
    },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn status(&self) -> StatusCode {
        match self {
            Error::InvalidRequest { status, .. } => *status,
            Error::UnsupportedVersion { .. } | Error::InvalidDocument { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Error::Render { .. } | Error::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Error::InvalidRequest { .. } => error_codes::INVALID_REQUEST,
            Error::UnsupportedVersion { .. } => error_codes::UNSUPPORTED_VERSION,
            Error::InvalidDocument { .. } => error_codes::INVALID_DOCUMENT,
            Error::Render { .. } => error_codes::RENDER_FAILED,
            Error::Internal { .. } => error_codes::INTERNAL,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidRequest { message, .. }
            | Error::InvalidDocument { message }
            | Error::Internal { message } => f.write_str(message),
            Error::UnsupportedVersion { version } => write!(
                f,
                "report document version {version} is not supported; this PDF renderer accepts {:?}",
                report_document::SUPPORTED_DOCUMENT_VERSIONS
            ),
            Error::Render { message } => write!(f, "cannot render the PDF: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = self.status();
        if status.is_server_error() {
            tracing::error!(error = %self, "request failed");
        }
        let body = PdfError {
            code: self.code().to_owned(),
            message: self.to_string(),
        };
        (status, Json(body)).into_response()
    }
}
