//! Report templates: YAML that lays out blocks and fills them with MiniJinja
//! expressions over the data context. Its JSON Schema
//! (`schemas/report-template.schema.json`) is the contract with template
//! authors.

pub mod crd;
pub mod registry;
pub mod store;

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::TemplateIssue;

/// Version of the template format. Bump it on breaking changes.
pub const TEMPLATE_VERSION: u32 = 1;

/// Template names that the server ships and that platform templates cannot
/// take. Only the general fallback is compiled in; report-specific
/// templates, such as `customized`, are deployed as platform templates from
/// `deploy/templates/`.
pub const BUILTIN_TEMPLATES: [(&str, &str); 1] =
    [("generic", include_str!("builtin/generic.yaml"))];

/// Whether `name` is taken by a built-in template.
pub fn is_builtin_name(name: &str) -> bool {
    BUILTIN_TEMPLATES
        .iter()
        .any(|(builtin, _)| *builtin == name)
}

/// The template used when nothing else is configured.
pub const FALLBACK_TEMPLATE: &str = "generic";

/// Fields that hold text accept MiniJinja template syntax such as
/// `{{ cluster.name }}`. Fields named as expressions (`when`, `forEach`,
/// `rows`, `alert`) hold one MiniJinja expression, with or without `{{ }}`,
/// and keep the value's type.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportTemplate {
    /// Must be 1.
    pub schema_version: u32,
    /// Name shown when choosing a template, by language.
    #[serde(default)]
    pub display_name: BTreeMap<String, String>,
    #[serde(default)]
    pub description: BTreeMap<String, String>,
    /// Language whose messages stand in for a missing one.
    pub default_language: String,
    /// Texts by language and key, read with `t('key', name=value)`.
    #[serde(default)]
    pub messages: BTreeMap<String, BTreeMap<String, String>>,
    /// Expressions evaluated once and available to every block.
    #[serde(default)]
    pub vars: Vars,
    /// Report title (text); also the default name of an export.
    pub title: String,
    /// Lines under the title (text); empty lines are left out.
    #[serde(default)]
    pub subtitles: Vec<String>,
    #[serde(default)]
    pub pdf: PdfTemplate,
    pub blocks: Vec<BlockTemplate>,
}

fn default_paper() -> String {
    "a4".to_owned()
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PdfTemplate {
    /// Typst paper name, such as `a4` or `us-letter`.
    #[serde(default = "default_paper")]
    pub paper: String,
    /// Accent color as `#rrggbb`.
    #[serde(default)]
    pub primary_color: Option<String>,
    /// Font family installed in the image, such as `Noto Sans CJK SC`; it is
    /// tried before the built-in fonts, which stand in for missing glyphs.
    #[serde(default)]
    pub font: Option<String>,
    /// Organization on the cover and in the header (text).
    #[serde(default)]
    pub organization: Option<String>,
    /// Logo as a `data:image/png;base64,...`, JPEG or SVG data URI.
    #[serde(default)]
    pub logo: Option<String>,
    /// Page header (text).
    #[serde(default)]
    pub header: Option<String>,
    /// Page footer (text).
    #[serde(default)]
    pub footer: Option<String>,
    #[serde(default)]
    pub cover: bool,
    /// Table of contents.
    #[serde(default)]
    pub toc: bool,
}

impl Default for PdfTemplate {
    fn default() -> Self {
        Self {
            paper: default_paper(),
            primary_color: None,
            font: None,
            organization: None,
            logo: None,
            header: None,
            footer: None,
            cover: false,
            toc: false,
        }
    }
}

/// A heading level: 1 or 2, or an expression giving one.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Level {
    Fixed(u8),
    Expression(String),
}

impl Default for Level {
    fn default() -> Self {
        Level::Fixed(1)
    }
}

/// Names and expressions evaluated in the current scope and added to it.
pub type Vars = BTreeMap<String, String>;

fn row_name() -> String {
    "row".to_owned()
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum BlockTemplate {
    /// Groups blocks; with `forEach` it repeats them for each item.
    Section {
        /// Expression; the block renders only when it is true.
        #[serde(default)]
        when: Option<String>,
        /// `name in expression`, such as `cluster in clusters`.
        #[serde(default)]
        for_each: Option<String>,
        /// Heading of the section (text).
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        level: Level,
        /// Cluster the section reports on (text), so the page can offer a cluster selection.
        #[serde(default)]
        cluster: Option<String>,
        /// Evaluated for each item, before `when`.
        #[serde(default)]
        vars: Vars,
        #[serde(default)]
        pdf_only: bool,
        blocks: Vec<BlockTemplate>,
    },
    Heading {
        #[serde(default)]
        when: Option<String>,
        #[serde(default)]
        level: Level,
        /// Text.
        text: String,
        #[serde(default)]
        pdf_only: bool,
    },
    Table {
        #[serde(default)]
        when: Option<String>,
        #[serde(default)]
        level: Level,
        /// Text.
        #[serde(default)]
        title: Option<String>,
        /// `name in expression`; the rows of each item follow one another.
        #[serde(default)]
        for_each: Option<String>,
        /// Expression giving the list of rows.
        rows: String,
        /// Name of the current row in column expressions.
        #[serde(default = "row_name", rename = "as")]
        row_as: String,
        /// Evaluated for each row, before the columns.
        #[serde(default)]
        vars: Vars,
        columns: Vec<ColumnTemplate>,
        /// Keeps the first rows only.
        #[serde(default)]
        limit: Option<usize>,
        /// Text shown for a table without rows.
        #[serde(default)]
        empty_text: Option<String>,
        #[serde(default)]
        pdf_only: bool,
    },
    Lines {
        #[serde(default)]
        when: Option<String>,
        lines: Vec<LineTemplate>,
        #[serde(default)]
        pdf_only: bool,
    },
    Descriptions {
        #[serde(default)]
        when: Option<String>,
        items: Vec<DescriptionTemplate>,
        #[serde(default)]
        pdf_only: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ColumnTemplate {
    /// Text.
    pub title: String,
    /// Text of the cell.
    pub value: String,
    /// Expression; a true value marks the cell abnormal.
    #[serde(default)]
    pub alert: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LineTemplate {
    /// `name in expression`; repeats the line for each item.
    #[serde(default)]
    pub for_each: Option<String>,
    /// Evaluated for each item, before `when`.
    #[serde(default)]
    pub vars: Vars,
    #[serde(default)]
    pub when: Option<String>,
    pub parts: Vec<PartTemplate>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PartTemplate {
    /// Text.
    pub text: String,
    #[serde(default)]
    pub alert: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DescriptionTemplate {
    #[serde(default)]
    pub when: Option<String>,
    /// Text.
    pub label: String,
    /// Text.
    pub value: String,
    #[serde(default)]
    pub alert: Option<String>,
}

/// Parses a template; structural problems come back as issues.
pub fn parse(source: &str, max_bytes: usize) -> Result<ReportTemplate, Vec<TemplateIssue>> {
    if source.len() > max_bytes {
        return Err(vec![TemplateIssue {
            path: String::new(),
            message: format!(
                "the template has {} bytes, more than the limit of {max_bytes}",
                source.len()
            ),
        }]);
    }
    serde_yaml::from_str::<ReportTemplate>(source).map_err(|error| {
        let path = error
            .location()
            .map(|location| format!("line {}, column {}", location.line(), location.column()))
            .unwrap_or_default();
        vec![TemplateIssue {
            path,
            message: error.to_string(),
        }]
    })
}

/// Splits `name in expression`.
pub fn parse_for_each(source: &str) -> Option<(&str, &str)> {
    let (name, expression) = source.trim().split_once(" in ")?;
    let name = name.trim();
    let expression = expression.trim();
    (is_identifier(name) && !expression.is_empty()).then_some((name, expression))
}

pub fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_template() {
        let template = parse(
            r#"
schemaVersion: 1
defaultLanguage: zh
title: "{{ t('title') }}"
blocks:
  - kind: section
    forEach: cluster in clusters
    blocks:
      - kind: table
        rows: "{{ cluster.findings }}"
        as: item
        columns:
          - { title: Name, value: "{{ item.name }}" }
"#,
            1 << 20,
        )
        .unwrap();
        let BlockTemplate::Section { blocks, level, .. } = &template.blocks[0] else {
            panic!("expected a section");
        };
        assert_eq!(*level, Level::Fixed(1));
        let BlockTemplate::Table { row_as, .. } = &blocks[0] else {
            panic!("expected a table");
        };
        assert_eq!(row_as, "item");
        assert_eq!(template.pdf.paper, "a4");
    }

    #[test]
    fn rejects_unknown_fields_and_kinds() {
        let unknown_field = parse(
            "schemaVersion: 1\ndefaultLanguage: zh\ntitle: x\nblocks:\n  - kind: heading\n    text: x\n    colour: red\n",
            1 << 20,
        );
        assert!(unknown_field.is_err());
        let unknown_kind = parse(
            "schemaVersion: 1\ndefaultLanguage: zh\ntitle: x\nblocks:\n  - kind: chart\n",
            1 << 20,
        );
        assert!(unknown_kind.is_err());
    }

    #[test]
    fn limits_the_size() {
        let issues = parse("schemaVersion: 1", 4).unwrap_err();
        assert!(issues[0].message.contains("limit"));
    }

    #[test]
    fn splits_for_each() {
        assert_eq!(
            parse_for_each(" cluster in clusters | sort(attribute='name') "),
            Some(("cluster", "clusters | sort(attribute='name')"))
        );
        assert_eq!(parse_for_each("1x in clusters"), None);
        assert_eq!(parse_for_each("clusters"), None);
    }
}
