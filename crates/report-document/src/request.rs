//! What the template service sends the PDF renderer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::document::ReportDocument;

/// Body of the PDF renderer's `POST /pdf`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PdfRequest {
    /// Title of the report and name of the PDF: 1 to 200 characters once
    /// surrounding whitespace is trimmed.
    pub name: String,
    pub document: ReportDocument,
}

/// Body of a failed `POST /pdf`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PdfError {
    /// Why it failed, so callers can tell failures apart: `invalidRequest`,
    /// `unsupportedVersion`, `invalidDocument`, `renderFailed` or `internal`.
    pub code: String,
    pub message: String,
}

/// Codes of [`PdfError`].
pub mod error_codes {
    /// The body could not be read.
    pub const INVALID_REQUEST: &str = "invalidRequest";
    /// The document's `schemaVersion` is not one the renderer accepts: the
    /// renderer is older or newer than the caller.
    pub const UNSUPPORTED_VERSION: &str = "unsupportedVersion";
    /// The document or name breaks a rule of the contract, such as an
    /// unknown paper or a logo over its budget.
    pub const INVALID_DOCUMENT: &str = "invalidDocument";
    /// Typst failed to compile or export the document.
    pub const RENDER_FAILED: &str = "renderFailed";
    pub const INTERNAL: &str = "internal";
}

/// Most characters the name of an exported report may have.
pub const MAX_NAME_CHARS: usize = 200;

/// The name of an exported report without surrounding whitespace, or why
/// it is refused.
pub fn check_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(format!(
            "the report name must have 1 to {MAX_NAME_CHARS} characters"
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_bounds_names() {
        assert_eq!(check_name("  巡检报告 "), Ok("巡检报告"));
        assert!(check_name(" ").is_err());
        assert!(check_name(&"x".repeat(MAX_NAME_CHARS)).is_ok());
        assert!(check_name(&"x".repeat(MAX_NAME_CHARS + 1)).is_err());
    }
}
