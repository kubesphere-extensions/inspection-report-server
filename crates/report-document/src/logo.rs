//! Checks of the logo a report document carries for its PDF: the PDF
//! renderer exports it with Typst, whose backend decodes the images and
//! rasterizes the SVG filters it holds, so a logo is bounded by the pixels
//! that takes. The template service checks a template's logo on save and
//! the PDF renderer checks the logo of every document it receives.

use std::{
    io::Cursor,
    sync::{Mutex, PoisonError},
};

use base64::Engine as _;

/// Height of the logo on the cover, in points; the header shows it at half
/// that. Logo checks size the SVG filters they bound by it.
pub const LOGO_HEIGHT: f32 = 36.0;

/// Decodes a logo and checks that it exports within its budget, returning
/// its file extension and bytes.
pub fn check_logo(uri: &str, max_bytes: usize) -> Result<(&'static str, Vec<u8>), String> {
    let (format, bytes) = decode_logo(uri, max_bytes)?;
    check_image(format, &bytes)?;
    Ok((format.extension(), bytes))
}

/// The image formats a logo may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogoFormat {
    Png,
    Jpeg,
    Svg,
}

impl LogoFormat {
    fn extension(self) -> &'static str {
        match self {
            LogoFormat::Png => "png",
            LogoFormat::Jpeg => "jpg",
            LogoFormat::Svg => "svg",
        }
    }
}

/// Decodes a `data:` URI logo, checking its type and size.
fn decode_logo(uri: &str, max_bytes: usize) -> Result<(LogoFormat, Vec<u8>), String> {
    let rest = uri
        .strip_prefix("data:")
        .ok_or_else(|| "the logo must be a data: URI".to_owned())?;
    let (meta, data) = rest
        .split_once(',')
        .ok_or_else(|| "the logo data URI has no data".to_owned())?;
    let format = match meta {
        "image/png;base64" => LogoFormat::Png,
        "image/jpeg;base64" => LogoFormat::Jpeg,
        "image/svg+xml;base64" => LogoFormat::Svg,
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
    Ok((format, bytes))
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
fn check_image(format: LogoFormat, bytes: &[u8]) -> Result<(), String> {
    let raster = match format {
        LogoFormat::Svg => return parse_svg(bytes).map(drop),
        LogoFormat::Png => image::ImageFormat::Png,
        LogoFormat::Jpeg => image::ImageFormat::Jpeg,
    };
    decode_raster(raster, bytes).map(drop).map_err(|error| {
        let extension = format.extension();
        format!("the logo is not a readable {extension} image: {error}")
    })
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
    let shown = LOGO_HEIGHT / tree.size().height();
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
    // krilla takes the bounding box through the stream's transform and then
    // through the group's, keeping the axis-aligned box each time, rather
    // than through the two composed. Doing the same keeps the estimate equal
    // to what it rasterizes, also under rotation and skew.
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
    let ts = usvg::Transform::from_scale(scale, scale).pre_concat(group.transform());
    canvas + held_filter_pixels(group, ts, canvas)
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
    pixels + held_filter_pixels(group, ts, canvas)
}

/// Pixels resvg rasterizes for the filters a group holds, drawn with `ts`
/// including the group's own transform: in its masks, however deep they
/// nest, in the images of its filters and in its children. resvg draws clip
/// paths as bare shapes, so their filters cost nothing.
fn held_filter_pixels(group: &usvg::Group, ts: usvg::Transform, canvas: f64) -> f64 {
    let mut pixels = 0.0;
    let mut mask = group.mask();
    while let Some(current) = mask {
        pixels += nested_filter_pixels(current.root(), ts, canvas);
        mask = current.mask();
    }
    for filter in group.filters() {
        for primitive in filter.primitives() {
            if let usvg::filter::Kind::Image(image) = primitive.kind() {
                pixels += nested_filter_pixels(image.root(), ts, canvas);
            }
        }
    }
    for node in group.children() {
        match node {
            usvg::Node::Group(child) => pixels += nested_filter_pixels(child, ts, canvas),
            // Patterns, nested SVG and the shapes of text.
            _ => node.subroots(|root| pixels += nested_filter_pixels(root, ts, canvas)),
        }
    }
    pixels
}

/// Pixels exporting the filters of an SVG logo takes, as the checks
/// estimate them; for the PDF renderer's tests, which compare the estimate
/// with what Typst rasterizes.
#[doc(hidden)]
pub fn svg_filter_pixels(svg: &str) -> f64 {
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).expect("a readable SVG");
    let shown = LOGO_HEIGHT / tree.size().height();
    filter_pixels(tree.root(), usvg::Transform::from_scale(shown, shown))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1 by 1 PNG, in base64.
    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    /// A 5000 by 1 PNG: small to send, wider than a logo may be.
    const PNG_5000X1: &str = "iVBORw0KGgoAAAANSUhEUgAAE4gAAAABCAAAAAAXehtUAAAAHElEQVR42u3BMQEAAADCoPVPbQo/oAAAAACAuwETiQABoJhm3QAAAABJRU5ErkJggg==";

    #[test]
    fn does_not_read_the_files_an_svg_names() {
        use base64::Engine as _;
        let path = std::env::temp_dir().join(format!("logo-{}.png", std::process::id()));
        std::fs::write(
            &path,
            base64::engine::general_purpose::STANDARD
                .decode(PNG_1X1)
                .unwrap(),
        )
        .unwrap();
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="1" height="1"><image width="1" height="1" xlink:href="{}"/></svg>"#,
            path.display()
        );
        // usvg's own options would read the file in.
        let read = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
        let checked = parse_svg(svg.as_bytes());
        std::fs::remove_file(&path).unwrap();
        assert!(read.root().has_children());
        assert!(!checked.unwrap().root().has_children());
    }

    /// An SVG logo of 10 by 10 units holding `body`.
    fn svg_logo(body: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10">{body}</svg>"#
        )
    }

    fn embedded_image(mime: &str, base64: &str) -> String {
        format!(r#"<image width="10" height="10" xlink:href="data:{mime};base64,{base64}"/>"#)
    }

    /// A group whose filter covers `side` by `side` units, however small the
    /// logo shows it.
    fn filtered_region(side: u32) -> String {
        format!(
            r#"<filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="{side}" height="{side}"><feFlood flood-color="red"/></filter><g filter="url(#f)"><rect width="10" height="10"/></g>"#
        )
    }

    #[test]
    fn checks_the_images_an_svg_logo_embeds() {
        use base64::Engine as _;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let check = |body: String| parse_svg(svg_logo(&body).as_bytes()).map(drop);
        assert_eq!(check(embedded_image("image/png", PNG_1X1)), Ok(()));
        // The same PNG as text, which usvg tells by its bytes.
        assert_eq!(check(embedded_image("text/plain", PNG_1X1)), Ok(()));

        // krilla shows WebP too.
        let mut webp = Vec::new();
        image::RgbaImage::new(1, 1)
            .write_to(&mut Cursor::new(&mut webp), image::ImageFormat::WebP)
            .unwrap();
        assert_eq!(check(embedded_image("image/webp", &encode(&webp))), Ok(()));
        assert_eq!(check(embedded_image("text/plain", &encode(&webp))), Ok(()));

        let png = base64::engine::general_purpose::STANDARD
            .decode(PNG_1X1)
            .unwrap();
        for refused in [
            embedded_image("image/png", PNG_5000X1),
            embedded_image("text/plain", PNG_5000X1),
            embedded_image("image/png", &encode(&png[..30])),
            embedded_image("image/webp", &encode(b"RIFF\0\0\0\0WEBPVP8 ")),
        ] {
            let error = check(refused.clone()).unwrap_err();
            assert!(error.contains("embeds"), "{refused}: {error}");
        }
    }

    #[test]
    fn bounds_the_pixels_an_svg_logo_takes_to_export() {
        let check = |body: String| parse_svg(svg_logo(&body).as_bytes()).map(drop);
        // A shadow as small as the logo.
        assert_eq!(
            check(
                r#"<filter id="s"><feGaussianBlur stdDeviation="1"/></filter><g filter="url(#s)"><rect width="10" height="10"/></g>"#
                    .to_owned()
            ),
            Ok(())
        );
        let error = check(filtered_region(10_000)).unwrap_err();
        assert!(error.contains("pixels"), "{error}");
        // The logo shows 10 units as 36pt, which krilla rasterizes at four
        // times: a region scaled down to show as small is cheap.
        assert_eq!(
            check(format!(
                r#"<g transform="scale(0.001)">{}</g>"#,
                filtered_region(10_000)
            )),
            Ok(())
        );

        // resvg rasterizes the filters nested in a filtered group at the scale
        // krilla chose, on top of the group's.
        let nested = format!(
            r#"<filter id="g" filterUnits="userSpaceOnUse" x="0" y="0" width="280" height="280"><feFlood flood-color="blue"/></filter><g filter="url(#g)">{}</g>"#,
            filtered_region(280)
        );
        let error = check(nested).unwrap_err();
        assert!(error.contains("pixels"), "{error}");

        // Images and filters share the budget: 280 units rasterize to 4032²
        // pixels, within it; a 1000 by 1000 image more is not.
        assert_eq!(check(filtered_region(280)), Ok(()));
        let mut png = Vec::new();
        image::GrayImage::new(1000, 1000)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let png = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(png)
        };
        assert_eq!(check(embedded_image("image/png", &png)), Ok(()));
        let error = check(filtered_region(280) + &embedded_image("image/png", &png)).unwrap_err();
        assert!(error.contains("pixels"), "{error}");
    }

    #[test]
    fn counts_filters_in_masks_however_deep_they_nest() {
        // A 10 unit filtered region shows as 36pt and rasterizes to 144² pixels.
        // Within it, the third mask of a chain holds a 100 unit region, which
        // resvg would draw at 1440² pixels but bounds to 25 times the canvas.
        let svg = svg_logo(&format!(
            r#"<filter id="o" filterUnits="userSpaceOnUse" x="0" y="0" width="10" height="10"><feFlood flood-color="blue"/></filter><mask id="m3">{}</mask><mask id="m2" mask="url(#m3)"><rect width="10" height="10" fill="white"/></mask><mask id="m1" mask="url(#m2)"><rect width="10" height="10" fill="white"/></mask><g filter="url(#o)"><g mask="url(#m1)"><rect width="10" height="10"/></g></g>"#,
            filtered_region(100)
        ));
        let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
        let shown = LOGO_HEIGHT / 10.0;
        let canvas = 144.0 * 144.0;
        assert_eq!(
            filter_pixels(tree.root(), usvg::Transform::from_scale(shown, shown)),
            canvas + RESVG_LAYER_AREA * canvas
        );
    }
}
