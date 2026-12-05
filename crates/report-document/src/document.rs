//! The report document: what the console renders and what the PDF is built
//! from. Its JSON Schema (`schemas/report-document.schema.json`) is the
//! contract with the console and the PDF renderer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Version of the report document contract. Bump it on breaking changes.
pub const REPORT_DOCUMENT_VERSION: u32 = 1;

/// Versions the PDF renderer accepts: the current one and, once there is
/// one, the one before, so a template service one release behind still
/// exports.
pub const SUPPORTED_DOCUMENT_VERSIONS: &[u32] = &[REPORT_DOCUMENT_VERSION];

/// Code of the notice of a render that ran out of time and left content out.
pub const RENDER_TIMEOUT_NOTICE: &str = "renderTimeout";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReportDocument {
    pub schema_version: u32,
    /// Language the report was rendered in, such as `zh` or `en`.
    pub language: String,
    pub title: String,
    /// Lines under the title, such as the inspection date.
    pub subtitles: Vec<String>,
    pub blocks: Vec<ReportBlock>,
    /// Clusters whose results could not be read; the console confirms an
    /// export that leaves them out.
    pub failed_clusters: Vec<String>,
    /// Messages for the reader, such as a render that ran out of time.
    pub notices: Vec<Notice>,
    pub template: TemplateRef,
    /// Layout parameters of the PDF; the page ignores them.
    pub pdf: PdfOptions,
}

impl ReportDocument {
    /// Whether the render ran out of time, so the document is cut short.
    pub fn timed_out(&self) -> bool {
        self.notices
            .iter()
            .any(|notice| notice.code == RENDER_TIMEOUT_NOTICE)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Notice {
    /// Stable identifier, such as `renderTimeout`.
    pub code: String,
    pub message: String,
}

/// The template a report was rendered with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateRef {
    pub name: String,
    /// Whether it is built in, the same as `scope` being `builtin`.
    pub builtin: bool,
    /// Where it comes from; names are unique only within a scope. Documents
    /// of template services from before scopes lack it, which reads as
    /// `platform`.
    #[serde(default)]
    pub scope: TemplateScope,
}

/// Where a template comes from.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum TemplateScope {
    /// Compiled into the template service, such as `generic`.
    Builtin,
    /// Shared by every tenant of the inspection service.
    #[default]
    Platform,
    /// Of the tenant whose route the request came through.
    Tenant,
}

impl TemplateScope {
    pub fn as_str(self) -> &'static str {
        match self {
            TemplateScope::Builtin => "builtin",
            TemplateScope::Platform => "platform",
            TemplateScope::Tenant => "tenant",
        }
    }

    /// The scope [`as_str`](Self::as_str) names; none for other strings.
    pub fn parse(scope: &str) -> Option<Self> {
        [Self::Builtin, Self::Platform, Self::Tenant]
            .into_iter()
            .find(|kind| kind.as_str() == scope)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PdfOptions {
    /// Typst paper name, such as `a4`.
    pub paper: String,
    /// Accent color as `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_color: Option<String>,
    /// Font family tried before the built-in ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    /// Logo as a `data:` URI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
    pub cover: bool,
    pub toc: bool,
}

/// A cell or a part of a line; an alert stands out from the text around it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ReportText {
    Plain(String),
    Alert { alert: String },
}

impl ReportText {
    pub fn text(&self) -> &str {
        match self {
            ReportText::Plain(text) => text,
            ReportText::Alert { alert } => alert,
        }
    }
}

impl From<&str> for ReportText {
    fn from(value: &str) -> Self {
        ReportText::Plain(value.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReportTable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub columns: Vec<String>,
    /// Every row has a cell for each column.
    pub rows: Vec<Vec<ReportText>>,
    pub empty_text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DescriptionItem {
    pub label: String,
    pub value: ReportText,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReportBlock {
    Heading {
        level: u8,
        text: String,
        #[serde(default, skip_serializing_if = "is_false")]
        pdf_only: bool,
    },
    Table {
        level: u8,
        table: ReportTable,
        #[serde(default, skip_serializing_if = "is_false")]
        pdf_only: bool,
    },
    /// Summary lines, each joined from its parts.
    Lines {
        lines: Vec<Vec<ReportText>>,
        #[serde(default, skip_serializing_if = "is_false")]
        pdf_only: bool,
    },
    Descriptions {
        items: Vec<DescriptionItem>,
        #[serde(default, skip_serializing_if = "is_false")]
        pdf_only: bool,
    },
    /// A group of blocks; `cluster` names the cluster it reports on, so the
    /// page can offer a cluster selection.
    Section {
        level: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cluster: Option<String>,
        blocks: Vec<ReportBlock>,
        #[serde(default, skip_serializing_if = "is_false")]
        pdf_only: bool,
    },
    /// A block of the template that failed to render.
    Error {
        message: String,
        /// Position of the block in the template, such as `blocks[2].blocks[0]`.
        path: String,
    },
}

impl ReportBlock {
    pub fn has_error(&self) -> bool {
        match self {
            ReportBlock::Error { .. } => true,
            ReportBlock::Section { blocks, .. } => blocks.iter().any(Self::has_error),
            _ => false,
        }
    }
}
