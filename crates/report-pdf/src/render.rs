//! Turns a report document into Typst source and compiles it to PDF. The
//! layout follows the reports of the KubeEye extension.
//!
//! Every text of the report enters the source as a Typst string literal,
//! never as markup, so characters such as `#`, `*`, `=`, `//` or `[` print
//! as they are.

use std::path::{Path, PathBuf};

use report_document::{
    ReportBlock, ReportDocument, ReportTable, ReportText, logo, logo::LOGO_HEIGHT, paper,
};
use typst::{foundations::Bytes, text::Font};
use typst_as_lib::TypstEngine;
use typst_layout::PagedDocument;

use crate::error::{Error, Result};

pub struct PdfRenderer {
    fonts: Vec<Font>,
    max_logo_bytes: usize,
}

impl PdfRenderer {
    /// Loads Typst's embedded fonts and the fonts under `font_dirs`, once.
    pub fn new(font_dirs: &[PathBuf], max_logo_bytes: usize) -> Self {
        let mut fonts: Vec<Font> = typst_assets::fonts()
            .flat_map(|data| Font::iter(Bytes::new(data)))
            .collect();
        for dir in font_dirs {
            load_fonts(dir, &mut fonts);
        }
        tracing::info!(count = fonts.len(), "loaded fonts for PDF reports");
        Self {
            fonts,
            max_logo_bytes,
        }
    }

    pub fn render(&self, document: &ReportDocument, name: &str) -> Result<Vec<u8>> {
        // Documents arrive over the network, so their PDF options are
        // checked here as the template service checks a template's.
        if !paper::is_paper(&document.pdf.paper) {
            return Err(Error::InvalidDocument {
                message: format!("{} is not a paper name", document.pdf.paper),
            });
        }
        let logo = match &document.pdf.logo {
            Some(uri) => Some(
                logo::check_logo(uri, self.max_logo_bytes)
                    .map_err(|message| Error::InvalidDocument { message })?,
            ),
            None => None,
        };
        let logo_path = logo
            .as_ref()
            .map(|(extension, _)| format!("logo.{extension}"));
        let source = typst_source(document, name, logo_path.as_deref());
        let mut builder = TypstEngine::builder()
            .fonts(self.fonts.clone())
            .with_static_source_file_resolver([("main.typ", source)]);
        if let (Some(path), Some((_, bytes))) = (&logo_path, logo) {
            builder = builder.with_static_file_resolver([(path.as_str(), bytes)]);
        }
        let engine = builder.build();
        let compiled: PagedDocument =
            engine
                .compile("main.typ")
                .output
                .map_err(|error| Error::Render {
                    message: format!("{error:?}"),
                })?;
        typst_pdf::pdf(&compiled, &typst_pdf::PdfOptions::default()).map_err(|error| {
            Error::Render {
                message: format!("{error:?}"),
            }
        })
    }
}

fn load_fonts(dir: &Path, fonts: &mut Vec<Font>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            load_fonts(&path, fonts);
            continue;
        }
        let is_font = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "ttf" | "otf" | "ttc" | "otc"
                )
            });
        if is_font && let Some(data) = map_font(&path) {
            fonts.extend(Font::iter(Bytes::new(data)));
        }
    }
}

/// Maps a font file instead of reading it, so the pages of a large font
/// collection such as Noto CJK stay reclaimable page cache shared with other
/// processes, and only the pages Typst touches are loaded.
fn map_font(path: &Path) -> Option<memmap2::Mmap> {
    let mapped = std::fs::File::open(path).and_then(|file| {
        // SAFETY: font directories are read-only for the server, such as
        // the fonts of the image. Writing a font file in place while it is
        // mapped, by truncating it or overwriting its bytes, breaks the
        // contract of `Mmap::map`: it may crash the process or change bytes
        // Typst holds as immutable. Replacing a file by rename or unlinking
        // it is safe, since the mapping keeps the old file.
        unsafe { memmap2::Mmap::map(&file) }
    });
    match mapped {
        Ok(data) => Some(data),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot load font file");
            None
        }
    }
}

/// A Typst string literal of the text.
pub fn typst_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            // Fonts have no glyph for a tab.
            '\t' => out.push_str("    "),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{{{:04x}}}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A Typst array; one element needs a trailing comma to stay an array.
fn typst_array(items: &[String]) -> String {
    match items.len() {
        0 => "()".to_owned(),
        1 => format!("({},)", items[0]),
        _ => format!("({})", items.join(", ")),
    }
}

/// Maximum consecutive ASCII characters without a line-break opportunity
/// before inserting a zero-width space fallback in normal-width columns.
const MAX_UNBREAKABLE_RUN: usize = 8;

/// Conservative upper bound (in pt) for a wide ASCII glyph at 9pt, used to
/// size the fallback break interval for narrow table columns.
const WIDE_ASCII_CHAR_PT: f64 = 8.5;

/// Horizontal cell padding in `findings-table` (`inset: (x: 8pt, y: 8pt)`).
const TABLE_CELL_H_INSET_PT: f64 = 16.0;

/// Extra horizontal padding inside `#let alert(...)` (`inset: (x: 3pt)`).
const ALERT_H_INSET_PT: f64 = 6.0;

/// Conservative upper bound (in pt) for a single ASCII glyph at 9pt, used to
/// decide whether an unbreakable ASCII token can fit in a column without
/// inserting soft breaks.
fn estimated_ascii_pt(c: char) -> f64 {
    if c.is_ascii_uppercase() {
        WIDE_ASCII_CHAR_PT
    } else {
        6.0
    }
}

/// Inserts zero-width spaces (`U+200B`) at soft line-break opportunities
/// inside ASCII tokens that may exceed `text_width_pt`, so Typst wraps
/// overflowing table cells while leaving tokens that already fit untouched
/// (preserving exact PDF text search and copy).
///
/// For overflowing tokens, prefers semantic boundaries (camelCase / PascalCase
/// transitions and identifier punctuation such as `-`, `/`, `_`, `.`, `:`),
/// falling back to breaking after `max_run` consecutive characters.
fn insert_soft_breaks(value: &str, text_width_pt: f64) -> String {
    let text_width_pt = text_width_pt.max(0.0);
    let max_run = max_run_for_width(text_width_pt);
    let mut out = String::with_capacity(value.len());
    let mut token = String::new();

    for c in value.chars() {
        if c.is_ascii() && !c.is_whitespace() {
            token.push(c);
        } else {
            flush_ascii_token(&token, text_width_pt, max_run, &mut out);
            token.clear();
            out.push(c);
        }
    }
    flush_ascii_token(&token, text_width_pt, max_run, &mut out);

    out
}

fn flush_ascii_token(token: &str, text_width_pt: f64, max_run: usize, out: &mut String) {
    if token.is_empty() {
        return;
    }
    let estimated_pt: f64 = token.chars().map(estimated_ascii_pt).sum();
    if estimated_pt <= text_width_pt {
        out.push_str(token);
        return;
    }

    let chars: Vec<char> = token.chars().collect();
    let mut run_len = 0usize;
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|idx| chars[idx]);
        let next = chars.get(i + 1).copied();

        let is_camel_boundary = match prev {
            Some(p) if run_len > 0 && c.is_ascii_uppercase() => {
                p.is_ascii_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()))
            }
            _ => false,
        };

        if is_camel_boundary || run_len >= max_run {
            out.push('\u{200b}');
            run_len = 0;
        }

        out.push(c);
        run_len += 1;

        // Explicitly insert a soft break after '-' and '/' as well: UAX #14
        // forbids breaking around '-' or '/' between digits (e.g. 123-456).
        if matches!(
            c,
            '-' | '/' | '_' | '.' | ':' | ',' | ';' | '=' | '?' | '&' | '@'
        ) {
            if next.is_some() {
                out.push('\u{200b}');
            }
            run_len = 0;
        }
    }
}

fn typst_text(text: &ReportText) -> String {
    match text {
        ReportText::Plain(text) => typst_string(text),
        ReportText::Alert { alert } => format!("alert({})", typst_string(alert)),
    }
}

fn typst_cell_text(text: &ReportText, col_width_pt: f64) -> String {
    match text {
        ReportText::Plain(text) => typst_string(&insert_soft_breaks(
            text,
            col_width_pt - TABLE_CELL_H_INSET_PT,
        )),
        ReportText::Alert { alert } => {
            let text_width_pt = col_width_pt - TABLE_CELL_H_INSET_PT - ALERT_H_INSET_PT;
            format!(
                "alert({})",
                typst_string(&insert_soft_breaks(alert, text_width_pt))
            )
        }
    }
}

fn max_run_for_width(text_width_pt: f64) -> usize {
    let chars = (text_width_pt.max(0.0) / WIDE_ASCII_CHAR_PT).floor() as usize;
    chars.clamp(1, MAX_UNBREAKABLE_RUN)
}

/// Usable horizontal content width (in pt) of the configured paper after
/// subtracting the page's horizontal margins (`2 * 1.3em` at `9pt`).
fn usable_page_width_pt(paper: &str) -> f64 {
    const A4_WIDTH_PT: f64 = 595.28;
    const PAGE_H_MARGIN_PT: f64 = 2.0 * 1.3 * 9.0;
    let width = paper
        .parse::<typst::layout::Paper>()
        .map(|p| p.width().to_pt())
        .unwrap_or(A4_WIDTH_PT);
    (width - PAGE_H_MARGIN_PT).max(0.0)
}

/// Estimates the single-line display width of a string in approximate ASCII
/// character units (non-ASCII characters count as 2).
fn display_width(text: &str) -> usize {
    text.lines()
        .map(|line| {
            line.chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0)
}

/// Computes proportional `fr` column weights from header and cell display
/// widths, clamped so short columns keep room for padding and long text
/// columns do not starve neighbors.
fn table_column_weights(table: &ReportTable) -> Vec<usize> {
    const PADDING_UNITS: usize = 6;
    const MIN_WEIGHT: usize = 12;
    const MAX_WEIGHT: usize = 32;

    table
        .columns
        .iter()
        .enumerate()
        .map(|(col, header)| {
            let mut max_w = display_width(header);
            for row in &table.rows {
                if let Some(cell) = row.get(col) {
                    let cell_text = match cell {
                        ReportText::Plain(s) => s.as_str(),
                        ReportText::Alert { alert } => alert.as_str(),
                    };
                    max_w = max_w.max(display_width(cell_text));
                }
            }
            (max_w + PADDING_UNITS).clamp(MIN_WEIGHT, MAX_WEIGHT)
        })
        .collect()
}

/// Typst language and region of a report language.
pub fn typst_language(language: &str) -> (String, Option<String>) {
    let lower = language.to_ascii_lowercase();
    let mut parts = lower.split(['-', '_']);
    let lang = parts.next().unwrap_or("en");
    let region = parts.next();
    match lang {
        "zh" => (
            "zh".into(),
            Some(match region {
                Some("tw") | Some("hk") => region.unwrap().to_owned(),
                _ => "cn".to_owned(),
            }),
        ),
        "tc" => ("zh".into(), Some("tw".into())),
        lang if lang.len() == 2 && lang.chars().all(|c| c.is_ascii_lowercase()) => {
            (lang.to_owned(), None)
        }
        _ => ("en".into(), None),
    }
}

/// Reports are set in sans throughout, which reads better than serif in
/// small table text on screen; weights alone set headings apart.
const FONTS: [&str; 4] = [
    "SimHei",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    // Typst's embedded fonts have no proportional sans, so without a CJK
    // font installed Latin text falls back to this serif.
    "Libertinus Serif",
];

/// The font list, with the template's font tried first.
fn font_list(font: Option<&str>) -> String {
    let mut names: Vec<String> = font.map(typst_string).into_iter().collect();
    names.extend(FONTS.iter().map(|name| typst_string(name)));
    format!("#let fonts = {}", typst_array(&names))
}

const PREAMBLE: &str = r##"#let line-stroke = 1pt + rgb("#cccccc60")

#let report-title(body) = {
  set text(tracking: 0.1em, size: 18pt)
  v(1em)
  body
  v(1em)
}

// Vertical padding is an outset so the badge does not grow the line box.
#let alert(body) = box(inset: (x: 3pt), outset: (y: 2pt), fill: rgb("#f5a623"), radius: 2pt, body)

#let summary-line(parts) = block(inset: (left: 2em), below: 0.6em, parts.join())

#let findings-table(headers, rows, empty, widths) = {
  set table.header(repeat: true)
  show table.cell: set align(left + horizon)
  show table.cell.where(y: 0): set align(left + top)
  let body = if rows.len() == 0 {
    (table.cell(colspan: headers.len(), align: center, empty),)
  } else {
    rows.flatten()
  }
  table(
    columns: widths,
    inset: (x: 8pt, y: 8pt),
    stroke: (x, y) => (top: if y == 0 { line-stroke } else { none }, bottom: line-stroke),
    table.header(..headers.map(header => strong(header))),
    ..body,
  )
}

#let descriptions(items) = table(
  columns: (auto, 1fr),
  inset: 8pt,
  stroke: (x, y) => (bottom: line-stroke),
  ..items.map(((label, value)) => (strong(label), value)).flatten(),
)

#let render-error(message, path) = block(
  inset: 8pt, radius: 2pt, stroke: 1pt + rgb("#ca2621"),
  text(fill: rgb("#ca2621"), message + " (" + path + ")"),
)
"##;

fn render_table(table: &ReportTable, level: u8, usable_width_pt: f64) -> String {
    let mut parts = Vec::new();
    if let Some(title) = &table.title {
        parts.push(format!("#heading(level: {level}, {})", typst_string(title)));
    }
    let weights = table_column_weights(table);
    let total_weight = weights.iter().sum::<usize>().max(1) as f64;
    let col_widths_pt: Vec<f64> = weights
        .iter()
        .map(|&w| usable_width_pt * (w as f64 / total_weight))
        .collect();

    let headers = typst_array(
        &table
            .columns
            .iter()
            .enumerate()
            .map(|(col, c)| {
                let width_pt = col_widths_pt.get(col).copied().unwrap_or(usable_width_pt);
                typst_string(&insert_soft_breaks(c, width_pt - TABLE_CELL_H_INSET_PT))
            })
            .collect::<Vec<_>>(),
    );
    let rows = typst_array(
        &table
            .rows
            .iter()
            .map(|row| {
                typst_array(
                    &row.iter()
                        .enumerate()
                        .map(|(col, cell)| {
                            let width_pt =
                                col_widths_pt.get(col).copied().unwrap_or(usable_width_pt);
                            typst_cell_text(cell, width_pt)
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>(),
    );
    let widths = typst_array(
        &weights
            .into_iter()
            .map(|w| format!("{w}fr"))
            .collect::<Vec<_>>(),
    );
    parts.push(format!(
        "#findings-table({headers}, {rows}, {}, {widths})",
        typst_string(&table.empty_text)
    ));
    parts.join("\n")
}

fn render_block(block: &ReportBlock, usable_width_pt: f64, out: &mut Vec<String>) {
    match block {
        ReportBlock::Heading { level, text, .. } => {
            out.push(format!("#heading(level: {level}, {})", typst_string(text)));
        }
        ReportBlock::Table { level, table, .. } => {
            out.push(render_table(table, *level, usable_width_pt))
        }
        ReportBlock::Lines { lines, .. } => {
            for parts in lines {
                out.push(format!(
                    "#summary-line({})",
                    typst_array(&parts.iter().map(typst_text).collect::<Vec<_>>())
                ));
            }
        }
        ReportBlock::Descriptions { items, .. } => {
            let items: Vec<String> = items
                .iter()
                .map(|item| {
                    format!(
                        "({}, {})",
                        typst_string(&item.label),
                        typst_cell_text(&item.value, usable_width_pt)
                    )
                })
                .collect();
            out.push(format!("#descriptions({})", typst_array(&items)));
        }
        ReportBlock::Section {
            level,
            title,
            blocks,
            ..
        } => {
            if let Some(title) = title {
                out.push(format!("#heading(level: {level}, {})", typst_string(title)));
            }
            for block in blocks {
                render_block(block, usable_width_pt, out);
            }
        }
        ReportBlock::Error { message, path } => {
            out.push(format!(
                "#render-error({}, {})",
                typst_string(message),
                typst_string(path)
            ));
        }
    }
}

/// Typst source of a report; `logo` is the virtual path of its logo. The
/// name the user exported the report under is its title, as the console's
/// export was; the template's title is only the default name.
pub fn typst_source(document: &ReportDocument, name: &str, logo: Option<&str>) -> String {
    let (lang, region) = typst_language(&document.language);
    let pdf = &document.pdf;
    let accent = pdf.primary_color.as_deref().unwrap_or("#242e42");
    // Typst parses paper names in any case but reads only lowercase ones
    // in source, and documents may come from any caller.
    let paper = if pdf.paper.is_empty() {
        "a4".to_owned()
    } else {
        pdf.paper.to_lowercase()
    };
    let optional = |value: &Option<String>| {
        value
            .as_deref()
            .map(typst_string)
            .unwrap_or_else(|| "none".into())
    };
    let mut parts = vec![
        font_list(pdf.font.as_deref()),
        PREAMBLE.to_owned(),
        format!("#set document(title: {})", typst_string(name)),
        format!(
            "#set page(paper: {}, margin: (x: 1.3em, y: 2.5em), header: {{ let h = {}; if h != none {{ align(right, text(size: 8pt, fill: gray, h)) }} }}, footer: context {{ let f = {}; set text(size: 8pt, fill: gray); grid(columns: (1fr, auto), if f != none {{ f }}, counter(page).display()) }})",
            typst_string(&paper),
            optional(&pdf.header),
            optional(&pdf.footer),
        ),
        format!(
            "#set text(lang: {}, region: {}, font: fonts, size: 9pt, fill: rgb(\"#242e42\"))",
            typst_string(&lang),
            region.as_deref().map(typst_string).unwrap_or_else(|| "none".into()),
        ),
        "#show strong: it => text(weight: \"semibold\", it.body)".into(),
        "#set par(spacing: 0.6em)".into(),
        "#set heading(numbering: (..nums) => { let parts = nums.pos(); if parts.len() == 1 { numbering(\"1.\", ..parts) } else { numbering(\"1.1\", ..parts) } })".into(),
        format!("#show heading: set text(fill: rgb({}))", typst_string(accent)),
        "#show heading.where(level: 1): set text(size: 16pt)".into(),
        "#show heading.where(level: 2): set text(size: 14pt)".into(),
        "#show heading: set block(above: 1.5em)".into(),
    ];
    if pdf.cover {
        let mut cover = vec![
            "#page(header: none, footer: none)[".to_owned(),
            "#v(25%)".to_owned(),
        ];
        if let Some(path) = logo {
            cover.push(format!(
                "#align(center, image({}, height: {LOGO_HEIGHT}pt))",
                typst_string(path)
            ));
            cover.push("#v(2em)".into());
        }
        cover.push(format!(
            "#align(center, text(size: 26pt, fill: rgb({}), {}))",
            typst_string(accent),
            typst_string(name)
        ));
        cover.push("#v(1em)".into());
        for subtitle in &document.subtitles {
            cover.push(format!(
                "#align(center, text(size: 12pt, {}))",
                typst_string(subtitle)
            ));
        }
        if let Some(organization) = &pdf.organization {
            cover.push("#v(1fr)".into());
            cover.push(format!(
                "#align(center, text(size: 12pt, {}))",
                typst_string(organization)
            ));
            cover.push("#v(3em)".into());
        }
        cover.push("]".into());
        parts.push(cover.join("\n"));
    } else if let Some(path) = logo {
        parts.push(format!(
            "#align(right, image({}, height: {}pt))",
            typst_string(path),
            LOGO_HEIGHT / 2.0
        ));
    }
    if pdf.toc {
        parts.push("#outline(depth: 2)\n#pagebreak()".into());
    }
    if !pdf.cover {
        parts.push(format!("#report-title({})", typst_string(name)));
        for subtitle in &document.subtitles {
            parts.push(format!("#text({})\n", typst_string(subtitle)));
        }
        parts.push("#v(0.5em)".into());
    }
    let usable_width_pt = usable_page_width_pt(&paper);
    let mut body = Vec::new();
    for block in &document.blocks {
        render_block(block, usable_width_pt, &mut body);
    }
    parts.extend(body);
    format!("{}\n", parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use report_document::{PdfOptions, REPORT_DOCUMENT_VERSION, TemplateRef};

    use super::*;

    fn sample_document() -> ReportDocument {
        ReportDocument {
            schema_version: REPORT_DOCUMENT_VERSION,
            language: "zh".into(),
            title: "巡检报告 #1 = *bold*".into(),
            subtitles: vec!["巡检日期：2026-12-01".into()],
            blocks: vec![
                ReportBlock::Lines {
                    lines: vec![vec![
                        "集群 host: ".into(),
                        ReportText::Alert {
                            alert: "异常".into(),
                        },
                    ]],
                    pdf_only: false,
                },
                ReportBlock::Section {
                    level: 1,
                    title: Some("host 集群".into()),
                    cluster: Some("host".into()),
                    blocks: vec![ReportBlock::Table {
                        level: 2,
                        table: ReportTable {
                            title: Some("资源 // [x]".into()),
                            columns: vec!["名称".into()],
                            rows: vec![vec!["a\tb\"c\\".into()]],
                            empty_text: "暂无数据".into(),
                        },
                        pdf_only: false,
                    }],
                    pdf_only: false,
                },
                ReportBlock::Error {
                    message: "boom".into(),
                    path: "blocks[2]".into(),
                },
            ],
            failed_clusters: vec![],
            notices: vec![],
            template: TemplateRef {
                name: "generic".into(),
                builtin: true,
                scope: report_document::TemplateScope::Builtin,
            },
            pdf: PdfOptions {
                paper: "a4".into(),
                toc: true,
                cover: true,
                organization: Some("KubeSphere".into()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn escapes_text_as_string_literals() {
        assert_eq!(
            typst_string("a\"b\\c\nd\te\u{1}"),
            "\"a\\\"b\\\\c\\nd    e\\u{0001}\""
        );
        let source = typst_source(&sample_document(), "December audit", None);
        assert!(source.contains("text(size: 26pt, fill: rgb(\"#242e42\"), \"December audit\")"));
        assert!(!source.contains("巡检报告 #1"));
        assert!(source.contains("\"资源 // [x]\""));
        assert!(source.contains("alert(\"异常\")"));
        assert!(source.contains("#render-error(\"boom\", \"blocks[2]\")"));

        let mut document = sample_document();
        document.pdf.cover = false;
        let source = typst_source(&document, "December audit", None);
        assert!(source.contains("#report-title(\"December audit\")"));

        document.pdf.font = Some("Noto Sans CJK SC".into());
        let source = typst_source(&document, "report", None);
        assert!(source.contains("#let fonts = (\"Noto Sans CJK SC\", \"SimHei\""));
        assert!(!source.contains("Times New Roman"));
    }

    #[test]
    fn maps_languages() {
        assert_eq!(typst_language("zh"), ("zh".into(), Some("cn".into())));
        assert_eq!(typst_language("zh-TW"), ("zh".into(), Some("tw".into())));
        assert_eq!(typst_language("en"), ("en".into(), None));
        assert_eq!(typst_language("x"), ("en".into(), None));
    }

    #[test]
    fn maps_the_fonts_of_a_directory() {
        let dir = std::env::temp_dir().join(format!("fonts-{}", std::process::id()));
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let data = typst_assets::fonts().next().unwrap();
        std::fs::write(nested.join("font.TTF"), data).unwrap();
        std::fs::write(dir.join("readme.txt"), "not a font").unwrap();
        let mut fonts = Vec::new();
        load_fonts(&dir, &mut fonts);
        std::fs::remove_dir_all(&dir).unwrap();
        let expected: Vec<Font> = Font::iter(Bytes::new(data)).collect();
        assert_eq!(fonts.len(), expected.len());
        assert_eq!(fonts[0].info(), expected[0].info());
    }

    #[test]
    fn compiles_a_pdf() {
        let renderer = PdfRenderer::new(&[], 1 << 20);
        let pdf = renderer.render(&sample_document(), "report").unwrap();
        assert!(pdf.starts_with(b"%PDF"));
    }

    #[test]
    fn writes_paper_names_in_lowercase() {
        // Typst reads only lowercase paper names in source; any case passes
        // the paper check.
        let renderer = PdfRenderer::new(&[], 1 << 20);
        for paper in ["A4", "US-Letter", "FR-Carré"] {
            let mut document = sample_document();
            document.pdf.paper = paper.into();
            let source = typst_source(&document, "report", None);
            let lowercase = paper.to_lowercase();
            assert!(
                source.contains(&format!("paper: \"{lowercase}\"")),
                "{paper}"
            );
            let pdf = renderer.render(&document, "report").unwrap();
            assert!(pdf.starts_with(b"%PDF"), "{paper}");
        }
    }

    /// An SVG logo of 10 by 10 units holding `body`.
    fn svg_logo(body: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10">{body}</svg>"#
        )
    }

    /// A group whose filter covers `side` by `side` units, however small the
    /// logo shows it.
    fn filtered_region(side: u32) -> String {
        format!(
            r#"<filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="{side}" height="{side}"><feFlood flood-color="red"/></filter><g filter="url(#f)"><rect width="10" height="10"/></g>"#
        )
    }

    /// The width and height of each image a PDF holds, as its dictionaries
    /// state them.
    fn pdf_image_sizes(pdf: &[u8]) -> Vec<(u64, u64)> {
        let text = String::from_utf8_lossy(pdf);
        let number = |text: &str| -> u64 {
            let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().unwrap()
        };
        let mut sizes: Vec<_> = text
            .split("/Width ")
            .skip(1)
            .map(|rest| (number(rest), number(rest.split("/Height ").nth(1).unwrap())))
            .collect();
        sizes.dedup();
        sizes
    }

    #[test]
    fn bounds_filters_by_what_export_rasterizes() {
        use base64::Engine as _;
        let renderer = PdfRenderer::new(&[], 1 << 20);
        for body in [
            filtered_region(100),
            // Shown smaller, rasterized smaller.
            format!(r#"<g transform="scale(0.001)">{}</g>"#, filtered_region(10_000)),
            // At most 5000 pixels a side.
            r#"<filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="10000" height="10"><feFlood flood-color="red"/></filter><g filter="url(#f)"><rect width="10" height="10"/></g>"#.to_owned(),
            // Isolated groups, masks and patterns draw into streams of their
            // own, which do not know how small the logo shows.
            format!(r#"<g transform="scale(0.1)"><g opacity="0.5">{}</g></g>"#, filtered_region(100)),
            format!(
                r#"<mask id="m"><g transform="scale(0.1)">{}</g></mask><g mask="url(#m)"><rect width="10" height="10"/></g>"#,
                filtered_region(100)
            ),
            format!(
                r#"<pattern id="p" width="10" height="10" patternUnits="userSpaceOnUse">{}</pattern><rect width="10" height="10" fill="url(#p)"/>"#,
                filtered_region(100)
            ),
            r#"<filter id="s"><feGaussianBlur stdDeviation="1"/></filter><g filter="url(#s)"><rect width="10" height="10"/></g>"#.to_owned(),
        ] {
            let svg = svg_logo(&body);
            let estimate = logo::svg_filter_pixels(&svg);
            let mut document = sample_document();
            document.pdf.cover = true;
            document.pdf.logo = Some(format!(
                "data:image/svg+xml;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&svg)
            ));
            let pdf = renderer.render(&document, "report").unwrap();
            let sizes = pdf_image_sizes(&pdf);
            assert_eq!(sizes.len(), 1, "{body}: {sizes:?}");
            let (width, height) = sizes[0];
            assert_eq!(estimate, (width * height) as f64, "{body}: {width}x{height}");
        }
    }

    #[test]
    fn knows_the_paper_names_typst_does() {
        use typst::foundations::{CastInfo, Reflect, Value};
        fn names(info: &CastInfo, out: &mut Vec<String>) {
            match info {
                CastInfo::Value(Value::Str(name), _) => out.push(name.to_string()),
                CastInfo::Union(infos) => infos.iter().for_each(|info| names(info, out)),
                _ => {}
            }
        }
        let mut typst = Vec::new();
        names(&<typst::layout::Paper as Reflect>::input(), &mut typst);
        typst.sort();
        let mut ours: Vec<String> = paper::PAPERS.iter().map(|name| name.to_string()).collect();
        ours.sort();
        assert_eq!(ours, typst);
    }

    #[test]
    fn inserts_soft_breaks_at_boundaries_and_long_runs() {
        // Tokens that fit in the column stay verbatim (searchable and copyable).
        assert_eq!(insert_soft_breaks("pod-12", 120.0), "pod-12");
        assert_eq!(insert_soft_breaks("unidock-agent", 120.0), "unidock-agent");
        assert_eq!(insert_soft_breaks("WARNING", 120.0), "WARNING");
        assert_eq!(
            insert_soft_breaks("当前资源镜像拉取策略为 Always", 120.0),
            "当前资源镜像拉取策略为 Always"
        );

        // Tokens exceeding the column width get semantic and fallback breaks.
        assert_eq!(
            insert_soft_breaks("ControllersImagePullPolicyRule", 100.0),
            "Controll\u{200b}ers\u{200b}Image\u{200b}Pull\u{200b}Policy\u{200b}Rule"
        );
        assert_eq!(
            insert_soft_breaks("HTTPServerStatus", 80.0),
            "HTTP\u{200b}Server\u{200b}Status"
        );
        assert_eq!(
            insert_soft_breaks("kube_system.pod:8080", 80.0),
            "kube_\u{200b}system.\u{200b}pod:\u{200b}8080"
        );
        assert_eq!(
            insert_soft_breaks("Deployment.apps/v1", 80.0),
            "Deployme\u{200b}nt.\u{200b}apps/\u{200b}v1"
        );
        assert_eq!(
            insert_soft_breaks("1234567-1234567", 70.0),
            "1234567-\u{200b}1234567"
        );
        assert_eq!(
            insert_soft_breaks("WARNING", 15.0),
            "W\u{200b}A\u{200b}R\u{200b}N\u{200b}I\u{200b}N\u{200b}G"
        );
        assert_eq!(
            insert_soft_breaks("9f86d081884c7d659a2feaa0", 80.0),
            "9f86d081\u{200b}884c7d65\u{200b}9a2feaa0"
        );
    }

    #[test]
    fn weights_table_columns_by_content() {
        let table = ReportTable {
            title: None,
            columns: vec![
                "Name".into(),
                "Kind".into(),
                "NameSpace".into(),
                "Message".into(),
                "Reason".into(),
                "Level".into(),
            ],
            rows: vec![vec![
                "unidock-agent".into(),
                "Deployment.apps/v1".into(),
                "unidock-system".into(),
                "ControllersImagePullPolicyRule".into(),
                "当前资源镜像拉取策略为 Always，需要修改为 IfNotPresent".into(),
                "WARNING".into(),
            ]],
            empty_text: "暂无巡检数据".into(),
        };
        let weights = table_column_weights(&table);
        assert_eq!(weights.len(), 6);
        // Long text columns get strictly more weight than short columns like Level.
        assert!(weights[3] > weights[5], "{weights:?}");
        assert!(weights[4] > weights[5], "{weights:?}");
    }

    #[test]
    fn long_table_cells_do_not_overlap_neighbors() {
        use typst::layout::{Frame, FrameItem, Point};

        fn collect_text_boxes(
            frame: &Frame,
            offset: Point,
            out: &mut Vec<(String, f64, f64, f64, f64)>,
        ) {
            for (pos, item) in frame.items() {
                let p = Point::new(offset.x + pos.x, offset.y + pos.y);
                match item {
                    FrameItem::Group(group) => collect_text_boxes(&group.frame, p, out),
                    FrameItem::Text(text) => {
                        let width = text.width().to_pt();
                        let height = text.size.to_pt();
                        out.push((
                            text.text.to_string(),
                            p.x.to_pt(),
                            p.x.to_pt() + width,
                            p.y.to_pt() - height,
                            p.y.to_pt(),
                        ));
                    }
                    _ => {}
                }
            }
        }

        let mut document = sample_document();
        document.pdf.cover = false;
        document.pdf.toc = false;
        document.blocks = vec![
            ReportBlock::Table {
                level: 2,
                table: ReportTable {
                    title: Some("资源配置 (1)".into()),
                    columns: vec![
                        "Name".into(),
                        "Kind".into(),
                        "NameSpace".into(),
                        "Message".into(),
                        "Reason".into(),
                        "Level".into(),
                    ],
                    rows: vec![
                        vec![
                            "unidock-agent".into(),
                            "Deployment.apps/v1".into(),
                            "unidock-system".into(),
                            "ControllersImagePullPolicyRule".into(),
                            "Always".into(),
                            "WARNING".into(),
                        ],
                        vec![
                            "pod-a".into(),
                            "Pod/v1".into(),
                            "default".into(),
                            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                                .into(),
                            "NextCol".into(),
                            "ERROR".into(),
                        ],
                    ],
                    empty_text: "暂无巡检数据".into(),
                },
                pdf_only: false,
            },
            ReportBlock::Table {
                level: 2,
                table: ReportTable {
                    title: Some("Wide table".into()),
                    columns: (1..=8).map(|i| format!("Col{i}")).collect(),
                    rows: vec![vec![
                        "AAAAAAAAAAAAAAAAAAAA".into(),
                        "bbbbbbbbbbbbbbbbbbbb".into(),
                        "ControllersImagePullPolicyRule".into(),
                        "unidock-system".into(),
                        "Deployment.apps/v1".into(),
                        "kube_system_controller_manager".into(),
                        "http://10.233.0.1:8080/api/v1".into(),
                        "WARNING".into(),
                    ]],
                    empty_text: "empty".into(),
                },
                pdf_only: false,
            },
            ReportBlock::Table {
                level: 2,
                table: ReportTable {
                    title: Some("Narrow short column".into()),
                    columns: (1..=8).map(|i| format!("Col{i}")).collect(),
                    rows: vec![
                        std::iter::once("WARNING".into())
                            .chain(std::iter::repeat_n("X".into(), 7))
                            .collect(),
                        std::iter::once("OK".into())
                            .chain(std::iter::repeat_n("one two three four five six".into(), 7))
                            .collect(),
                    ],
                    empty_text: "empty".into(),
                },
                pdf_only: false,
            },
            ReportBlock::Table {
                level: 2,
                table: ReportTable {
                    title: Some("Hyphenated digits".into()),
                    columns: (1..=6).map(|i| format!("Col{i}")).collect(),
                    rows: vec![vec![
                        "1234567-1234567-1234567-1234567-1234567-1234567-1234567-1234567".into(),
                        "Next".into(),
                        "Last".into(),
                        "A".into(),
                        "B".into(),
                        "C".into(),
                    ]],
                    empty_text: "empty".into(),
                },
                pdf_only: false,
            },
            ReportBlock::Table {
                level: 2,
                table: ReportTable {
                    title: Some("Long alert badge".into()),
                    columns: vec!["Alert".into(), "Next".into(), "Last".into()],
                    rows: vec![vec![
                        ReportText::Alert {
                            alert: "0123456789abcdef".repeat(6),
                        },
                        "Next".into(),
                        "Last".into(),
                    ]],
                    empty_text: "empty".into(),
                },
                pdf_only: false,
            },
            ReportBlock::Table {
                level: 2,
                table: ReportTable {
                    title: Some("Multi-page table".into()),
                    columns: vec!["ID".into(), "Name".into(), "Status".into()],
                    rows: (1..=70)
                        .map(|i| {
                            vec![
                                ReportText::Plain(i.to_string()),
                                ReportText::Plain(format!("pod-{i}")),
                                "Ready".into(),
                            ]
                        })
                        .collect(),
                    empty_text: "empty".into(),
                },
                pdf_only: false,
            },
        ];

        let renderer = PdfRenderer::new(&[], 1 << 20);
        let source = typst_source(&document, "report", None);
        let engine = TypstEngine::builder()
            .fonts(renderer.fonts.clone())
            .with_static_source_file_resolver([("main.typ", source)])
            .build();
        let compiled: PagedDocument = engine.compile("main.typ").output.unwrap();
        assert!(compiled.pages().len() >= 2, "expected a multi-page PDF");

        // Verify per page that no two text boxes on the same line overlap horizontally,
        // and that short identifiers like "pod-12" remain searchable without U+200B.
        let mut found_pod_12 = false;
        for (page_index, page) in compiled.pages().iter().enumerate() {
            let mut boxes = Vec::new();
            collect_text_boxes(&page.frame, Point::zero(), &mut boxes);
            for (text, ..) in &boxes {
                if text == "pod-12" {
                    found_pod_12 = true;
                }
                if text.starts_with("pod-") {
                    assert!(
                        !text.contains('\u{200b}'),
                        "short identifier should not contain U+200B: {text:?}"
                    );
                }
            }
            for i in 0..boxes.len() {
                for j in (i + 1)..boxes.len() {
                    let (ref t1, x1_min, x1_max, y1_min, y1_max) = boxes[i];
                    let (ref t2, x2_min, x2_max, y2_min, y2_max) = boxes[j];
                    let y_overlap = y1_min < y2_max - 1.0 && y2_min < y1_max - 1.0;
                    let x_overlap = x1_min < x2_max - 0.5 && x2_min < x1_max - 0.5;
                    assert!(
                        !(y_overlap && x_overlap),
                        "page {} text boxes overlap: {t1:?} ({x1_min:.1}..{x1_max:.1}, y={y1_min:.1}..{y1_max:.1}) vs {t2:?} ({x2_min:.1}..{x2_max:.1}, y={y2_min:.1}..{y2_max:.1})",
                        page_index + 1,
                    );
                }
            }
        }
        assert!(found_pod_12, "expected exact 'pod-12' without U+200B");
    }
}
