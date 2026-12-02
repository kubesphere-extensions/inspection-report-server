//! Evaluates a report template against a data context into a report
//! document. A block that fails renders as an error block and the others
//! carry on; the limits bound what one template can cost.

pub mod filters;
pub mod format;
pub mod helpers;

use std::{
    cell::Cell,
    collections::BTreeMap,
    io::Cursor,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use base64::Engine as _;
use minijinja::{
    Environment, ErrorKind, UndefinedBehavior, Value,
    value::{Kwargs, Serde, ValueKind, merge_maps},
};

use crate::{
    context::DataContext,
    document::{
        DescriptionItem, Notice, PdfOptions, RENDER_TIMEOUT_NOTICE, REPORT_DOCUMENT_VERSION,
        ReportBlock, ReportDocument, ReportTable, ReportText, TemplateRef,
    },
    error::TemplateIssue,
    template::{
        BlockTemplate, Level, LineTemplate, ReportTemplate, TEMPLATE_VERSION, Vars, is_identifier,
        parse_for_each,
    },
};

#[derive(Debug, Clone)]
pub struct Limits {
    /// MiniJinja fuel for one expression or text.
    pub fuel: u64,
    /// Time one report may take to render.
    pub timeout: Duration,
    /// Blocks in one report, counting the blocks of sections.
    pub max_blocks: usize,
    /// Rows of one table, or items of one `forEach`.
    pub max_rows: usize,
    /// Size of a decoded logo.
    pub max_logo_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 200_000,
            timeout: Duration::from_secs(5),
            max_blocks: 2_000,
            max_rows: 5_000,
            max_logo_bytes: 512 * 1024,
        }
    }
}

pub struct Engine {
    env: Environment<'static>,
    limits: Limits,
}

/// Everything a render needs besides the engine.
pub struct RenderInput<'a> {
    pub template: &'a ReportTemplate,
    pub template_ref: TemplateRef,
    pub context: &'a DataContext,
    /// Notices known before rendering, such as a template fallback.
    pub notices: Vec<Notice>,
}

type BlockResult<T> = Result<T, String>;

impl Engine {
    pub fn new(limits: Limits) -> Self {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Chainable);
        env.set_fuel(Some(limits.fuel));
        env.set_formatter(|out, state, value| {
            if matches!(value.kind(), ValueKind::Number | ValueKind::Bool) {
                return out.write_str(&filters::display(value)).map_err(|_| {
                    minijinja::Error::new(ErrorKind::WriteFailure, "formatting failed")
                });
            }
            minijinja::escape_formatter(out, state, value)
        });
        filters::register(&mut env);
        helpers::register(&mut env, limits.max_rows);
        Self { env, limits }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Problems found without data: syntax of every text and expression,
    /// levels, names and PDF parameters.
    pub fn validate(&self, template: &ReportTemplate) -> Vec<TemplateIssue> {
        let mut checker = Checker::default();
        if template.schema_version != TEMPLATE_VERSION {
            checker.issue(
                "schemaVersion",
                format!("schemaVersion must be {TEMPLATE_VERSION}"),
            );
        }
        if template.default_language.trim().is_empty() {
            checker.issue(
                "defaultLanguage",
                "defaultLanguage must not be empty".into(),
            );
        }
        checker.vars(&template.vars, "vars");
        checker.text(&template.title, "title");
        for (index, subtitle) in template.subtitles.iter().enumerate() {
            checker.text(subtitle, &format!("subtitles[{index}]"));
        }
        let pdf = &template.pdf;
        if pdf.paper.parse::<typst::layout::Paper>().is_err() {
            checker.issue(
                "pdf.paper",
                format!(
                    "{} is not a Typst paper name, such as a4 or us-letter",
                    pdf.paper
                ),
            );
        }
        if pdf
            .font
            .as_deref()
            .is_some_and(|font| font.trim().is_empty())
        {
            checker.issue("pdf.font", "pdf.font must not be empty".into());
        }
        if let Some(color) = &pdf.primary_color {
            let valid = color.len() == 7
                && color.starts_with('#')
                && color[1..].chars().all(|c| c.is_ascii_hexdigit());
            if !valid {
                checker.issue(
                    "pdf.primaryColor",
                    format!("{color} is not a #rrggbb color"),
                );
            }
        }
        for (path, value) in [
            ("pdf.organization", &pdf.organization),
            ("pdf.header", &pdf.header),
            ("pdf.footer", &pdf.footer),
        ] {
            checker.optional_text(value, path);
        }
        if let Some(logo) = &pdf.logo
            && let Err(message) = decode_logo(logo, self.limits.max_logo_bytes)
                .and_then(|(extension, bytes)| check_image(extension, bytes))
        {
            checker.issue("pdf.logo", message);
        }
        checker.blocks(&template.blocks, "blocks");
        checker.issues
    }

    /// Renders a report. It does not fail: problems become error blocks and
    /// notices.
    pub fn render(&self, input: RenderInput<'_>) -> ReportDocument {
        let RenderInput {
            template,
            template_ref,
            context,
            mut notices,
        } = input;
        let lang = context.lang.clone();
        let mut walker = Walker {
            engine: self,
            deadline: Instant::now() + self.limits.timeout,
            timed_out: Cell::new(false),
            blocks: 0,
            over_limit: false,
            stopped: false,
            empty_text: language_chain(&lang, &template.default_language)
                .iter()
                .find_map(|lang| template.messages.get(lang)?.get("noData").cloned())
                .unwrap_or_else(|| default_empty_text(&lang).to_owned()),
        };

        let mut base = merge_maps([
            Value::from(Serde(context)),
            Value::from(BTreeMap::from([(
                "t".to_owned(),
                translator(template, &lang),
            )])),
        ]);
        let mut globals = BTreeMap::new();
        for (name, source) in &template.vars {
            match walker.eval(source, &base) {
                Ok(value) => {
                    globals.insert(name.clone(), value);
                }
                Err(message) => notices.push(Notice {
                    code: "varError".into(),
                    message: format!("vars.{name}: {message}"),
                }),
            }
        }
        if !globals.is_empty() {
            base = merge_maps([base, Value::from(globals)]);
        }

        let title = match walker.text(&template.title, &base) {
            Ok(title) if !title.trim().is_empty() => title,
            Ok(_) => fallback_title(template, &lang),
            Err(message) => {
                notices.push(Notice {
                    code: "titleError".into(),
                    message: format!("title: {message}"),
                });
                fallback_title(template, &lang)
            }
        };
        let mut subtitles = Vec::new();
        for (index, subtitle) in template.subtitles.iter().enumerate() {
            match walker.text(subtitle, &base) {
                Ok(text) if !text.trim().is_empty() => subtitles.push(text),
                Ok(_) => {}
                Err(message) => notices.push(Notice {
                    code: "subtitleError".into(),
                    message: format!("subtitles[{index}]: {message}"),
                }),
            }
        }
        let blocks = walker.blocks(&template.blocks, &base, "blocks");

        let mut pdf_text = |source: &Option<String>, path: &str| {
            let source = source.as_ref()?;
            match walker.text(source, &base) {
                Ok(text) => Some(text).filter(|text| !text.trim().is_empty()),
                Err(message) => {
                    notices.push(Notice {
                        code: "pdfError".into(),
                        message: format!("{path}: {message}"),
                    });
                    None
                }
            }
        };
        let organization = pdf_text(&template.pdf.organization, "pdf.organization");
        let header = pdf_text(&template.pdf.header, "pdf.header");
        let footer = pdf_text(&template.pdf.footer, "pdf.footer");
        if walker.timed_out.get() {
            notices.push(Notice {
                code: RENDER_TIMEOUT_NOTICE.into(),
                message: TIMEOUT_MESSAGE.into(),
            });
        }
        let pdf = PdfOptions {
            // Typst reads paper names in lowercase only, though it parses any case.
            paper: template.pdf.paper.to_lowercase(),
            primary_color: template.pdf.primary_color.clone(),
            font: template.pdf.font.clone(),
            organization,
            logo: template.pdf.logo.clone(),
            header,
            footer,
            cover: template.pdf.cover,
            toc: template.pdf.toc,
        };

        ReportDocument {
            schema_version: REPORT_DOCUMENT_VERSION,
            language: lang,
            title,
            subtitles,
            blocks,
            failed_clusters: context
                .clusters
                .iter()
                .filter(|cluster| cluster.error.is_some())
                .map(|cluster| cluster.name.clone())
                .collect(),
            notices,
            template: template_ref,
            pdf,
        }
    }
}

fn fallback_title(template: &ReportTemplate, lang: &str) -> String {
    language_chain(lang, &template.default_language)
        .iter()
        .find_map(|lang| template.display_name.get(lang))
        .cloned()
        .unwrap_or_else(|| "Inspection Report".to_owned())
}

/// Languages to look a message up in: the requested one, its base, the
/// template's default.
pub fn language_chain(lang: &str, default: &str) -> Vec<String> {
    let mut chain = vec![lang.to_owned()];
    if let Some((base, _)) = lang.split_once(['-', '_']) {
        chain.push(base.to_owned());
    }
    chain.push(default.to_owned());
    chain.dedup();
    chain
}

/// `t('key', name=value)`: the message in the report language with
/// `{name}` replaced. An unknown key reads as `default` when given, as
/// itself otherwise.
fn translator(template: &ReportTemplate, lang: &str) -> Value {
    let tables: Vec<BTreeMap<String, String>> = language_chain(lang, &template.default_language)
        .iter()
        .filter_map(|lang| template.messages.get(lang).cloned())
        .collect();
    Value::from_function(
        move |key: &str, kwargs: Kwargs| -> Result<String, minijinja::Error> {
            let fallback: Option<Value> = kwargs.get("default")?;
            let mut text = match tables.iter().find_map(|table| table.get(key)) {
                Some(text) => text.clone(),
                None => fallback
                    .as_ref()
                    .map(filters::display)
                    .unwrap_or_else(|| key.to_owned()),
            };
            let names: Vec<String> = kwargs
                .args()
                .filter(|name| *name != "default")
                .map(str::to_owned)
                .collect();
            for name in names {
                let value: Value = kwargs.get(&name)?;
                text = text.replace(&format!("{{{name}}}"), &filters::display(&value));
            }
            Ok(text)
        },
    )
}

fn default_empty_text(lang: &str) -> &'static str {
    if lang.starts_with("zh") {
        "暂无数据"
    } else {
        "No data"
    }
}

/// The expression of a field that holds one, with or without `{{ }}`.
fn expression_source(source: &str) -> &str {
    let trimmed = source.trim();
    if let Some(inner) = trimmed
        .strip_prefix("{{")
        .and_then(|rest| rest.strip_suffix("}}"))
        && !inner.contains("{{")
        && !inner.contains("}}")
    {
        return inner.trim();
    }
    trimmed
}

fn is_literal(source: &str) -> bool {
    !source.contains("{{") && !source.contains("{%") && !source.contains("{#")
}

/// Decodes a `data:` URI logo, checking its type and size.
pub fn decode_logo(uri: &str, max_bytes: usize) -> Result<(&'static str, Vec<u8>), String> {
    let rest = uri
        .strip_prefix("data:")
        .ok_or_else(|| "the logo must be a data: URI".to_owned())?;
    let (meta, data) = rest
        .split_once(',')
        .ok_or_else(|| "the logo data URI has no data".to_owned())?;
    let extension = match meta {
        "image/png;base64" => "png",
        "image/jpeg;base64" => "jpg",
        "image/svg+xml;base64" => "svg",
        _ => return Err("the logo must be a base64 PNG, JPEG or SVG".to_owned()),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|error| format!("the logo is not valid base64: {error}"))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "the logo has {} bytes, more than the limit of {max_bytes}",
            bytes.len()
        ));
    }
    Ok((extension, bytes))
}

/// Largest width and height of a logo, in pixels.
pub const MAX_LOGO_SIDE: u32 = 4096;

/// Most pixels exporting a logo may take: those of the images it decodes
/// and of the SVG filters it rasterizes, together.
pub const MAX_LOGO_PIXELS: u64 = MAX_LOGO_SIDE as u64 * MAX_LOGO_SIDE as u64;

/// How much krilla, Typst's PDF backend, scales up the region of an SVG
/// filter it rasterizes, beyond the scale the region shows at.
const FILTER_RASTER_SCALE: f32 = 4.0;

/// Most pixels krilla rasterizes a filtered region to on either side.
const FILTER_RASTER_SIDE: f32 = 5000.0;

/// How much larger than its canvas resvg lets a layer grow, by area.
const RESVG_LAYER_AREA: f64 = 25.0;

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Fails unless the logo decodes as the image its data URI declares and
/// exports within its pixel budget, so a broken logo is found on load
/// rather than on every export. It decodes with bounded memory and keeps
/// nothing: Typst's decoders memoize for the whole process, and previews
/// would pile up their logos there.
fn check_image(extension: &str, bytes: Vec<u8>) -> Result<(), String> {
    let format = match extension {
        "svg" => return parse_svg(&bytes).map(drop),
        "png" => image::ImageFormat::Png,
        _ => image::ImageFormat::Jpeg,
    };
    decode_raster(format, &bytes)
        .map(drop)
        .map_err(|error| format!("the logo is not a readable {extension} image: {error}"))
}

/// Decodes an image no larger than a logo may be, returning its pixels.
fn decode_raster(format: image::ImageFormat, bytes: &[u8]) -> Result<u64, String> {
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_LOGO_SIDE);
    limits.max_image_height = Some(MAX_LOGO_SIDE);
    limits.max_alloc = Some(MAX_LOGO_PIXELS * 4);
    reader.limits(limits);
    let image = reader.decode().map_err(|error| error.to_string())?;
    Ok(u64::from(image.width()) * u64::from(image.height()))
}

/// Parses an SVG logo the way Typst exports it, never reading the files it
/// names. Compressed SVG inflates without a bound, so it is refused, also
/// in the images an SVG embeds, and Typst never sees it on export. krilla
/// decodes the embedded images and rasterizes filters, so they share the
/// pixel budget of a logo.
fn parse_svg(bytes: &[u8]) -> Result<usvg::Tree, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "the logo is not SVG text; compressed SVG is not accepted".to_owned())?;
    // Pixels of the embedded images so far, or why one is refused.
    let embedded = Mutex::new(Ok(0));
    let tree = {
        let options = usvg::Options {
            resources_dir: None,
            image_href_resolver: usvg::ImageHrefResolver {
                resolve_data: Box::new(|mime, data, options| {
                    let mut cost = embedded.lock().unwrap_or_else(PoisonError::into_inner);
                    let spent = *cost.as_ref().ok()?;
                    *cost = embedded_pixels(mime, &data).map(|pixels| spent + pixels);
                    if cost.as_ref().is_ok_and(|pixels| *pixels > MAX_LOGO_PIXELS) {
                        *cost = Err(format!(
                            "the images the logo embeds have more than {MAX_LOGO_PIXELS} pixels"
                        ));
                    }
                    if cost.is_err() {
                        return None;
                    }
                    drop(cost);
                    (usvg::ImageHrefResolver::default_data_resolver())(mime, data, options)
                }),
                resolve_string: Box::new(|_, _| None),
            },
            ..usvg::Options::default()
        };
        usvg::Tree::from_str(text, &options)
            .map_err(|error| format!("the logo is not a readable svg image: {error}"))?
    };
    let embedded = embedded
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)?;
    // Points per SVG unit at the largest size a report shows the logo.
    let shown = crate::pdf::LOGO_HEIGHT / tree.size().height();
    let filters = filter_pixels(tree.root(), usvg::Transform::from_scale(shown, shown));
    if embedded as f64 + filters > MAX_LOGO_PIXELS as f64 {
        return Err(format!(
            "the logo needs more than {MAX_LOGO_PIXELS} pixels for its images and filters"
        ));
    }
    Ok(tree)
}

/// Pixels krilla decodes for an image an SVG logo embeds. usvg reads the
/// rest as nested SVG, whose filters count with the others, or skips it.
fn embedded_pixels(mime: &str, data: &[u8]) -> Result<u64, String> {
    use image::ImageFormat::{Gif, Jpeg, Png, WebP};
    if data.starts_with(&GZIP_MAGIC) {
        return Err("the logo embeds a compressed SVG, which is not accepted".to_owned());
    }
    let format = match mime {
        "image/jpg" | "image/jpeg" => Jpeg,
        "image/png" => Png,
        "image/gif" => Gif,
        "image/webp" => WebP,
        "text/plain" => match image::guess_format(data) {
            Ok(format @ (Jpeg | Png | Gif | WebP)) => format,
            _ => return Ok(0),
        },
        _ => return Ok(0),
    };
    decode_raster(format, data)
        .map_err(|error| format!("the logo embeds an image that is not readable: {error}"))
}

/// Pixels krilla rasterizes to export the filters of a group and of all it
/// holds, as `krilla-svg` draws them. `ts` is the transform of the content
/// stream the group draws into: krilla scales a filtered region by how
/// large it shows there, and starts a stream with no transform for an
/// isolated group, a mask, a clip path it cannot express natively and a
/// pattern.
fn filter_pixels(group: &usvg::Group, ts: usvg::Transform) -> f64 {
    if !group.filters().is_empty() {
        return rasterized_filter_pixels(group, ts);
    }
    let mut pixels = 0.0;
    if let Some(clip_path) = group.clip_path() {
        pixels += clip_path_filter_pixels(clip_path);
    }
    if let Some(mask) = group.mask() {
        pixels += mask_filter_pixels(mask);
    }
    let isolated = group.isolate()
        || group.opacity() != usvg::Opacity::ONE
        || group.mask().is_some()
        || group.blend_mode() != usvg::BlendMode::Normal;
    let ts = if isolated {
        usvg::Transform::identity()
    } else {
        ts.pre_concat(group.transform())
    };
    for node in group.children() {
        match node {
            usvg::Node::Group(child) => pixels += filter_pixels(child, ts),
            usvg::Node::Image(image) => {
                if let usvg::ImageKind::SVG(tree) = image.kind() {
                    pixels += filter_pixels(tree.root(), ts);
                }
            }
            // Patterns, each drawn in a stream of its own.
            usvg::Node::Path(_) | usvg::Node::Text(_) => node.subroots(|root| {
                pixels += filter_pixels(root, usvg::Transform::identity());
            }),
        }
    }
    pixels
}

fn clip_path_filter_pixels(clip_path: &usvg::ClipPath) -> f64 {
    filter_pixels(clip_path.root(), clip_path.transform())
        + clip_path.clip_path().map_or(0.0, clip_path_filter_pixels)
}

fn mask_filter_pixels(mask: &usvg::Mask) -> f64 {
    filter_pixels(mask.root(), usvg::Transform::identity())
        + mask.mask().map_or(0.0, mask_filter_pixels)
}

/// Pixels of the image krilla rasterizes a filtered group into with resvg,
/// and of the filters resvg rasterizes within it.
fn rasterized_filter_pixels(group: &usvg::Group, ts: usvg::Transform) -> f64 {
    let bbox = group.layer_bounding_box();
    let (Some(region), Some(shown)) = (
        bbox.transform(group.transform()),
        bbox.transform(ts)
            .and_then(|shown| shown.transform(group.transform())),
    ) else {
        return 0.0;
    };
    let scale = ((shown.width() / region.width()).max(shown.height() / region.height())
        * FILTER_RASTER_SCALE)
        .min(FILTER_RASTER_SIDE / region.width())
        .min(FILTER_RASTER_SIDE / region.height());
    let canvas =
        f64::from((region.width() * scale).round()) * f64::from((region.height() * scale).round());
    let mut pixels = canvas;
    let ts = usvg::Transform::from_scale(scale, scale).pre_concat(group.transform());
    group_subroots(group, &mut |root| {
        pixels += nested_filter_pixels(root, ts, canvas)
    });
    for node in group.children() {
        match node {
            usvg::Node::Group(child) => pixels += nested_filter_pixels(child, ts, canvas),
            // Patterns, nested SVG and the shapes of text.
            _ => node.subroots(|root| pixels += nested_filter_pixels(root, ts, canvas)),
        }
    }
    pixels
}

/// The clip paths, masks and filter images of a group, as
/// `usvg::Node::subroots` gives them for a group node.
fn group_subroots(group: &usvg::Group, f: &mut dyn FnMut(&usvg::Group)) {
    if let Some(clip_path) = group.clip_path() {
        f(clip_path.root());
        if let Some(clip_path) = clip_path.clip_path() {
            f(clip_path.root());
        }
    }
    if let Some(mask) = group.mask() {
        f(mask.root());
        if let Some(mask) = mask.mask() {
            f(mask.root());
        }
    }
    for filter in group.filters() {
        for primitive in filter.primitives() {
            if let usvg::filter::Kind::Image(image) = primitive.kind() {
                f(image.root());
            }
        }
    }
}

/// Pixels resvg rasterizes for the filters of a group and of all it holds,
/// drawing it with `ts` onto a canvas of `canvas` pixels: each filtered
/// region as large as it shows, but at most what resvg lets a layer take.
fn nested_filter_pixels(group: &usvg::Group, ts: usvg::Transform, canvas: f64) -> f64 {
    let ts = ts.pre_concat(group.transform());
    let mut pixels = 0.0;
    if !group.filters().is_empty()
        && let Some(region) = group.layer_bounding_box().transform(ts)
    {
        pixels +=
            (f64::from(region.width()) * f64::from(region.height())).min(RESVG_LAYER_AREA * canvas);
    }
    group_subroots(group, &mut |root| {
        pixels += nested_filter_pixels(root, ts, canvas)
    });
    for node in group.children() {
        match node {
            usvg::Node::Group(child) => pixels += nested_filter_pixels(child, ts, canvas),
            // Patterns, nested SVG and the shapes of text.
            _ => node.subroots(|root| pixels += nested_filter_pixels(root, ts, canvas)),
        }
    }
    pixels
}

/// Collects the problems of a template found without data.
#[derive(Default)]
struct Checker {
    issues: Vec<TemplateIssue>,
}

impl Checker {
    fn issue(&mut self, path: &str, message: String) {
        self.issues.push(TemplateIssue {
            path: path.to_owned(),
            message,
        });
    }

    fn text(&mut self, source: &str, path: &str) {
        if is_literal(source) {
            return;
        }
        if let Err(error) = Environment::new().template_from_str(source) {
            self.issue(path, describe(&error));
        }
    }

    fn optional_text(&mut self, source: &Option<String>, path: &str) {
        if let Some(source) = source {
            self.text(source, path);
        }
    }

    fn expression(&mut self, source: &str, path: &str) {
        if let Err(error) = Environment::new().compile_expression(expression_source(source)) {
            self.issue(path, describe(&error));
        }
    }

    fn optional_expression(&mut self, source: &Option<String>, path: &str) {
        if let Some(source) = source {
            self.expression(source, path);
        }
    }

    fn for_each(&mut self, source: &Option<String>, path: &str) {
        let Some(source) = source else { return };
        match parse_for_each(source) {
            Some((_, expression)) => self.expression(expression, path),
            None => self.issue(path, "forEach must read `name in expression`".into()),
        }
    }

    fn vars(&mut self, vars: &Vars, path: &str) {
        for (name, source) in vars {
            if !is_identifier(name) {
                self.issue(&format!("{path}.{name}"), format!("{name} is not a name"));
            }
            self.expression(source, &format!("{path}.{name}"));
        }
    }

    fn level(&mut self, level: &Level, path: &str) {
        match level {
            Level::Fixed(level) if (1..=2).contains(level) => {}
            Level::Fixed(level) => self.issue(path, format!("level must be 1 or 2, not {level}")),
            Level::Expression(source) => self.expression(source, path),
        }
    }

    fn blocks(&mut self, blocks: &[BlockTemplate], path: &str) {
        for (index, block) in blocks.iter().enumerate() {
            let at = format!("{path}[{index}]");
            match block {
                BlockTemplate::Section {
                    when,
                    for_each,
                    title,
                    level,
                    cluster,
                    vars,
                    blocks,
                    ..
                } => {
                    self.for_each(for_each, &format!("{at}.forEach"));
                    self.vars(vars, &format!("{at}.vars"));
                    self.optional_expression(when, &format!("{at}.when"));
                    self.optional_text(title, &format!("{at}.title"));
                    self.optional_text(cluster, &format!("{at}.cluster"));
                    self.level(level, &format!("{at}.level"));
                    self.blocks(blocks, &format!("{at}.blocks"));
                }
                BlockTemplate::Heading {
                    when, level, text, ..
                } => {
                    self.optional_expression(when, &format!("{at}.when"));
                    self.level(level, &format!("{at}.level"));
                    self.text(text, &format!("{at}.text"));
                }
                BlockTemplate::Table {
                    when,
                    level,
                    title,
                    for_each,
                    rows,
                    row_as,
                    vars,
                    columns,
                    empty_text,
                    ..
                } => {
                    self.optional_expression(when, &format!("{at}.when"));
                    self.level(level, &format!("{at}.level"));
                    self.optional_text(title, &format!("{at}.title"));
                    self.for_each(for_each, &format!("{at}.forEach"));
                    self.expression(rows, &format!("{at}.rows"));
                    if !is_identifier(row_as) {
                        self.issue(&format!("{at}.as"), format!("{row_as} is not a name"));
                    }
                    self.vars(vars, &format!("{at}.vars"));
                    self.optional_text(empty_text, &format!("{at}.emptyText"));
                    if columns.is_empty() {
                        self.issue(&format!("{at}.columns"), "a table needs a column".into());
                    }
                    for (column_index, column) in columns.iter().enumerate() {
                        let at = format!("{at}.columns[{column_index}]");
                        self.text(&column.title, &format!("{at}.title"));
                        self.text(&column.value, &format!("{at}.value"));
                        self.optional_expression(&column.alert, &format!("{at}.alert"));
                    }
                }
                BlockTemplate::Lines { when, lines, .. } => {
                    self.optional_expression(when, &format!("{at}.when"));
                    for (line_index, line) in lines.iter().enumerate() {
                        let at = format!("{at}.lines[{line_index}]");
                        self.for_each(&line.for_each, &format!("{at}.forEach"));
                        self.vars(&line.vars, &format!("{at}.vars"));
                        self.optional_expression(&line.when, &format!("{at}.when"));
                        for (part_index, part) in line.parts.iter().enumerate() {
                            let at = format!("{at}.parts[{part_index}]");
                            self.text(&part.text, &format!("{at}.text"));
                            self.optional_expression(&part.alert, &format!("{at}.alert"));
                        }
                    }
                }
                BlockTemplate::Descriptions { when, items, .. } => {
                    self.optional_expression(when, &format!("{at}.when"));
                    for (item_index, item) in items.iter().enumerate() {
                        let at = format!("{at}.items[{item_index}]");
                        self.optional_expression(&item.when, &format!("{at}.when"));
                        self.text(&item.label, &format!("{at}.label"));
                        self.text(&item.value, &format!("{at}.value"));
                        self.optional_expression(&item.alert, &format!("{at}.alert"));
                    }
                }
            }
        }
    }
}

const TIMEOUT_MESSAGE: &str = "rendering took too long; the rest of the report is left out";

struct Walker<'e> {
    engine: &'e Engine,
    deadline: Instant,
    /// A check found the deadline passed, so content was left out.
    timed_out: Cell<bool>,
    /// Blocks produced so far, each counted once.
    blocks: usize,
    /// A block was refused because the report reached `max_blocks`.
    over_limit: bool,
    /// Nothing more renders: the deadline passed or the limit was reported.
    stopped: bool,
    /// Text of a table without rows that names none.
    empty_text: String,
}

/// A context with more names.
fn with_vars(ctx: &Value, vars: BTreeMap<String, Value>) -> Value {
    if vars.is_empty() {
        return ctx.clone();
    }
    merge_maps([ctx.clone(), Value::from(vars)])
}

fn with_var(ctx: &Value, name: &str, value: Value) -> Value {
    with_vars(ctx, BTreeMap::from([(name.to_owned(), value)]))
}

impl Walker<'_> {
    /// Counts one more block, or refuses it once the report is full.
    fn admit(&mut self) -> bool {
        if self.blocks >= self.engine.limits.max_blocks {
            self.over_limit = true;
            return false;
        }
        self.blocks += 1;
        true
    }

    /// Fails once the render runs past its deadline. Every text and
    /// expression checks it, and loops check it per item.
    fn check_deadline(&self) -> BlockResult<()> {
        if Instant::now() > self.deadline {
            self.timed_out.set(true);
            return Err(TIMEOUT_MESSAGE.to_owned());
        }
        Ok(())
    }

    /// Puts an error block in place of a block that failed. Past the
    /// deadline it stops the report, whatever context the message carries;
    /// other error blocks count toward the limit.
    fn fail(&mut self, out: &mut Vec<ReportBlock>, message: String, path: String) {
        let timeout = self.timed_out.get();
        if timeout {
            self.stopped = true;
        }
        if timeout || self.admit() {
            out.push(ReportBlock::Error { message, path });
        }
    }

    fn text(&self, source: &str, ctx: &Value) -> BlockResult<String> {
        self.check_deadline()?;
        if is_literal(source) {
            return Ok(source.to_owned());
        }
        self.engine
            .env
            .render_str(source, ctx.clone())
            .map_err(|error| describe(&error))
    }

    fn optional_text(&self, source: &Option<String>, ctx: &Value) -> BlockResult<Option<String>> {
        match source {
            Some(source) => {
                Ok(Some(self.text(source, ctx)?).filter(|text| !text.trim().is_empty()))
            }
            None => Ok(None),
        }
    }

    fn eval(&self, source: &str, ctx: &Value) -> BlockResult<Value> {
        self.check_deadline()?;
        let expression = self
            .engine
            .env
            .compile_expression_owned(expression_source(source).to_owned())
            .map_err(|error| describe(&error))?;
        expression
            .eval(ctx.clone())
            .map_err(|error| describe(&error))
    }

    fn condition(&self, source: &Option<String>, ctx: &Value, missing: bool) -> BlockResult<bool> {
        match source {
            None => Ok(missing),
            Some(source) => Ok(self.eval(source, ctx)?.is_true()),
        }
    }

    fn level(&self, level: &Level, ctx: &Value) -> BlockResult<u8> {
        match level {
            Level::Fixed(level) => Ok(*level),
            Level::Expression(source) => {
                let value = self.eval(source, ctx)?;
                match filters::to_number(&value) {
                    Some(level) if level == 1.0 || level == 2.0 => Ok(level as u8),
                    _ => Err(format!("level must be 1 or 2, not {value}")),
                }
            }
        }
    }

    fn vars(&self, vars: &Vars, ctx: &Value) -> BlockResult<Value> {
        let mut values = BTreeMap::new();
        for (name, source) in vars {
            let value = self
                .eval(source, ctx)
                .map_err(|message| format!("vars.{name}: {message}"))?;
            values.insert(name.clone(), value);
        }
        Ok(with_vars(ctx, values))
    }

    /// The items of a list, the first `take` of them when given. A list
    /// over `max_rows` fails unless `take` keeps it within the limit.
    fn items(&self, source: &str, ctx: &Value, take: Option<usize>) -> BlockResult<Vec<Value>> {
        let value = self.eval(source, ctx)?;
        if matches!(value.kind(), ValueKind::Undefined | ValueKind::None) {
            return Ok(Vec::new());
        }
        let max = self.engine.limits.max_rows;
        let iter = value
            .try_iter()
            .map_err(|_| format!("{} is not a list", expression_source(source)))?;
        if let Some(take) = take.filter(|take| *take <= max) {
            return Ok(iter.take(take).collect());
        }
        let items: Vec<Value> = iter.take(max + 1).collect();
        if items.len() > max {
            return Err(format!(
                "{} has more than {max} items",
                expression_source(source)
            ));
        }
        Ok(items)
    }

    /// The context of each item of `name in expression`, or the context
    /// itself without a `forEach`.
    fn scopes(&self, for_each: &Option<String>, ctx: &Value) -> BlockResult<Vec<Value>> {
        let Some(source) = for_each else {
            return Ok(vec![ctx.clone()]);
        };
        let (name, expression) = parse_for_each(source)
            .ok_or_else(|| "forEach must read `name in expression`".to_owned())?;
        Ok(self
            .items(expression, ctx, None)?
            .into_iter()
            .map(|item| with_var(ctx, name, item))
            .collect())
    }

    fn marked(&self, text: String, alert: &Option<String>, ctx: &Value) -> BlockResult<ReportText> {
        Ok(if self.condition(alert, ctx, false)? {
            ReportText::Alert { alert: text }
        } else {
            ReportText::Plain(text)
        })
    }

    fn blocks(&mut self, templates: &[BlockTemplate], ctx: &Value, path: &str) -> Vec<ReportBlock> {
        let mut out = Vec::new();
        for (index, template) in templates.iter().enumerate() {
            if self.stopped {
                break;
            }
            let at = format!("{path}[{index}]");
            match self
                .check_deadline()
                .and_then(|()| self.block(template, ctx, &at))
            {
                Ok(blocks) => {
                    // Sections count what they produce while they expand.
                    let counted = matches!(template, BlockTemplate::Section { .. });
                    for block in blocks {
                        if counted || self.admit() {
                            out.push(block);
                        } else {
                            break;
                        }
                    }
                }
                Err(message) => self.fail(&mut out, message, at.clone()),
            }
            if self.over_limit && !self.stopped {
                self.stopped = true;
                out.push(ReportBlock::Error {
                    message: format!(
                        "the report has more than {} blocks; the rest is left out",
                        self.engine.limits.max_blocks
                    ),
                    path: at,
                });
            }
        }
        out
    }

    fn block(
        &mut self,
        template: &BlockTemplate,
        ctx: &Value,
        path: &str,
    ) -> BlockResult<Vec<ReportBlock>> {
        match template {
            BlockTemplate::Section {
                when,
                for_each,
                title,
                level,
                cluster,
                vars,
                pdf_only,
                blocks,
            } => {
                let mut out = Vec::new();
                for (index, scope) in self.scopes(for_each, ctx)?.into_iter().enumerate() {
                    if self.stopped {
                        break;
                    }
                    let at = if for_each.is_some() {
                        format!("{path}[{index}]")
                    } else {
                        path.to_owned()
                    };
                    // Each section stands alone: one that fails, such as for
                    // one cluster's data, is an error block in its place.
                    let head = (|| {
                        self.check_deadline()?;
                        let scope = self.vars(vars, &scope)?;
                        if !self.condition(when, &scope, true)? {
                            return Ok(None);
                        }
                        let level = self.level(level, &scope)?;
                        let title = self.optional_text(title, &scope)?;
                        let cluster = self.optional_text(cluster, &scope)?;
                        Ok(Some((scope, level, title, cluster)))
                    })();
                    let (scope, level, title, cluster) = match head {
                        Ok(Some(head)) => head,
                        Ok(None) => continue,
                        Err(message) => {
                            self.fail(&mut out, message, at);
                            if self.over_limit {
                                break;
                            }
                            continue;
                        }
                    };
                    if !self.admit() {
                        break;
                    }
                    let children = self.blocks(blocks, &scope, &format!("{at}.blocks"));
                    out.push(ReportBlock::Section {
                        level,
                        title,
                        cluster,
                        blocks: children,
                        pdf_only: *pdf_only,
                    });
                }
                Ok(out)
            }
            BlockTemplate::Heading {
                when,
                level,
                text,
                pdf_only,
            } => {
                if !self.condition(when, ctx, true)? {
                    return Ok(Vec::new());
                }
                Ok(vec![ReportBlock::Heading {
                    level: self.level(level, ctx)?,
                    text: self.text(text, ctx)?,
                    pdf_only: *pdf_only,
                }])
            }
            BlockTemplate::Table {
                when,
                level,
                title,
                for_each,
                rows,
                row_as,
                vars,
                columns,
                limit,
                empty_text,
                pdf_only,
            } => {
                if !self.condition(when, ctx, true)? {
                    return Ok(Vec::new());
                }
                let max = self.engine.limits.max_rows;
                let mut table_rows = Vec::new();
                for scope in self.scopes(for_each, ctx)? {
                    // Rows past the limit are neither read nor counted.
                    let remaining = limit.map(|limit| limit.saturating_sub(table_rows.len()));
                    if remaining == Some(0) {
                        break;
                    }
                    for item in self.items(rows, &scope, remaining)? {
                        self.check_deadline()?;
                        if table_rows.len() >= max {
                            return Err(format!("the table has more than {max} rows"));
                        }
                        let row_ctx = with_vars(
                            &scope,
                            BTreeMap::from([
                                (row_as.clone(), item),
                                ("rowIndex".to_owned(), Value::from(table_rows.len())),
                            ]),
                        );
                        let row_ctx = self.vars(vars, &row_ctx)?;
                        let cells = columns
                            .iter()
                            .map(|column| {
                                let text = self.text(&column.value, &row_ctx)?;
                                self.marked(text, &column.alert, &row_ctx)
                            })
                            .collect::<BlockResult<Vec<_>>>()?;
                        table_rows.push(cells);
                    }
                }
                let headers = columns
                    .iter()
                    .map(|column| self.text(&column.title, ctx))
                    .collect::<BlockResult<Vec<_>>>()?;
                Ok(vec![ReportBlock::Table {
                    level: self.level(level, ctx)?,
                    table: ReportTable {
                        title: self.optional_text(title, ctx)?,
                        columns: headers,
                        rows: table_rows,
                        empty_text: match empty_text {
                            Some(source) => self.text(source, ctx)?,
                            None => self.empty_text.clone(),
                        },
                    },
                    pdf_only: *pdf_only,
                }])
            }
            BlockTemplate::Lines {
                when,
                lines,
                pdf_only,
            } => {
                if !self.condition(when, ctx, true)? {
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                for line in lines {
                    out.extend(self.line(line, ctx)?);
                }
                if out.is_empty() {
                    return Ok(Vec::new());
                }
                Ok(vec![ReportBlock::Lines {
                    lines: out,
                    pdf_only: *pdf_only,
                }])
            }
            BlockTemplate::Descriptions {
                when,
                items,
                pdf_only,
            } => {
                if !self.condition(when, ctx, true)? {
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                for item in items {
                    if !self.condition(&item.when, ctx, true)? {
                        continue;
                    }
                    let value = self.text(&item.value, ctx)?;
                    out.push(DescriptionItem {
                        label: self.text(&item.label, ctx)?,
                        value: self.marked(value, &item.alert, ctx)?,
                    });
                }
                Ok(vec![ReportBlock::Descriptions {
                    items: out,
                    pdf_only: *pdf_only,
                }])
            }
        }
    }

    fn line(&self, line: &LineTemplate, ctx: &Value) -> BlockResult<Vec<Vec<ReportText>>> {
        let mut out = Vec::new();
        for scope in self.scopes(&line.for_each, ctx)? {
            self.check_deadline()?;
            let scope = self.vars(&line.vars, &scope)?;
            if !self.condition(&line.when, &scope, true)? {
                continue;
            }
            let parts = line
                .parts
                .iter()
                .map(|part| {
                    let text = self.text(&part.text, &scope)?;
                    self.marked(text, &part.alert, &scope)
                })
                .collect::<BlockResult<Vec<_>>>()?;
            out.push(parts);
        }
        Ok(out)
    }
}

/// An error as a template author reads it.
fn describe(error: &minijinja::Error) -> String {
    let mut message = match error.detail() {
        Some(detail) => format!("{}: {detail}", error.kind()),
        None => error.kind().to_string(),
    };
    if let Some(line) = error.line() {
        message.push_str(&format!(" (line {line})"));
    }
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        message.push_str(&format!(" ({inner})"));
        source = inner.source();
    }
    message
}

#[cfg(test)]
mod tests;
