//! JSON Schemas of the contracts, checked into `schemas/`. Regenerate them
//! with `UPDATE_SCHEMAS=1 cargo test schemas_are_current`.

use report_document::{
    ReportDocument,
    request::{PdfError, PdfRequest},
};

use crate::{
    context::DataContext,
    server::{
        ContextBody, CreateTemplateBody, DefaultTemplateBody, ExportBody, PreviewBody, ReportBody,
        UpdateTemplateBody,
    },
    template::ReportTemplate,
};

pub fn schemas() -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "report-document.schema.json",
            serde_json::to_value(schemars::schema_for!(ReportDocument)).expect("schema serializes"),
        ),
        (
            "report-template.schema.json",
            serde_json::to_value(schemars::schema_for!(ReportTemplate)).expect("schema serializes"),
        ),
        (
            "data-context.schema.json",
            serde_json::to_value(schemars::schema_for!(DataContext)).expect("schema serializes"),
        ),
        (
            "report-request.schema.json",
            serde_json::to_value(schemars::schema_for!(ReportBody)).expect("schema serializes"),
        ),
        (
            "export-request.schema.json",
            serde_json::to_value(schemars::schema_for!(ExportBody)).expect("schema serializes"),
        ),
        (
            "context-request.schema.json",
            serde_json::to_value(schemars::schema_for!(ContextBody)).expect("schema serializes"),
        ),
        (
            "preview-request.schema.json",
            serde_json::to_value(schemars::schema_for!(PreviewBody)).expect("schema serializes"),
        ),
        (
            "template-create-request.schema.json",
            serde_json::to_value(schemars::schema_for!(CreateTemplateBody))
                .expect("schema serializes"),
        ),
        (
            "template-update-request.schema.json",
            serde_json::to_value(schemars::schema_for!(UpdateTemplateBody))
                .expect("schema serializes"),
        ),
        (
            "pdf-request.schema.json",
            serde_json::to_value(schemars::schema_for!(PdfRequest)).expect("schema serializes"),
        ),
        (
            "pdf-error.schema.json",
            serde_json::to_value(schemars::schema_for!(PdfError)).expect("schema serializes"),
        ),
        (
            "template-default-request.schema.json",
            serde_json::to_value(schemars::schema_for!(DefaultTemplateBody))
                .expect("schema serializes"),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn schemas_are_current() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas");
        let update = std::env::var_os("UPDATE_SCHEMAS").is_some();
        for (name, schema) in schemas() {
            let text = format!("{}\n", serde_json::to_string_pretty(&schema).unwrap());
            let path = dir.join(name);
            if update {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &text).unwrap();
                continue;
            }
            let current = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                current == text,
                "{name} is out of date; run UPDATE_SCHEMAS=1 cargo test schemas_are_current"
            );
        }
    }
}
