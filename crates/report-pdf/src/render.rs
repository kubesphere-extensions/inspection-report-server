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

fn typst_text(text: &ReportText) -> String {
    match text {
        ReportText::Plain(text) => typst_string(text),
        ReportText::Alert { alert } => format!("alert({})", typst_string(alert)),
    }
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

#let findings-table(headers, rows, empty) = {
  set table.header(repeat: true)
  show table.cell: set align(left + horizon)
  show table.cell.where(y: 0): set align(left + top)
  let body = if rows.len() == 0 {
    (table.cell(colspan: headers.len(), align: center, empty),)
  } else {
    rows.flatten()
  }
  table(
    columns: (auto,) + (1fr,) * (headers.len() - 1),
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

fn render_table(table: &ReportTable, level: u8) -> String {
    let mut parts = Vec::new();
    if let Some(title) = &table.title {
        parts.push(format!("#heading(level: {level}, {})", typst_string(title)));
    }
    let headers = typst_array(
        &table
            .columns
            .iter()
            .map(|c| typst_string(c))
            .collect::<Vec<_>>(),
    );
    let rows = typst_array(
        &table
            .rows
            .iter()
            .map(|row| typst_array(&row.iter().map(typst_text).collect::<Vec<_>>()))
            .collect::<Vec<_>>(),
    );
    parts.push(format!(
        "#findings-table({headers}, {rows}, {})",
        typst_string(&table.empty_text)
    ));
    parts.join("\n")
}

fn render_block(block: &ReportBlock, out: &mut Vec<String>) {
    match block {
        ReportBlock::Heading { level, text, .. } => {
            out.push(format!("#heading(level: {level}, {})", typst_string(text)));
        }
        ReportBlock::Table { level, table, .. } => out.push(render_table(table, *level)),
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
                        typst_text(&item.value)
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
                render_block(block, out);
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
    let mut body = Vec::new();
    for block in &document.blocks {
        render_block(block, &mut body);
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
}
