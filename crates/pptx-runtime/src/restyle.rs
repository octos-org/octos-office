//! Pure-Rust DeckCraft restyle & manuscript extraction for existing `.pptx` decks.
//!
//! Replaces direct PowerPoint / `python-pptx` / LibreOffice manipulation (e.g. KDN
//! technical-report restyling) with native DeckCraft DOM transformation:
//! - `action: "extract_manuscript"` extracts every slide's exact source text shapes
//!   (indices, boxes, paragraphs, runs) and speaker notes, optionally rendering PNG previews.
//! - `action: "restyle"` opens an existing `.pptx`, preserves slide order, speaker notes,
//!   and every source text shape's paragraphs/runs verbatim while applying new visual layouts,
//!   replacement backgrounds, native DrawingML shapes, and optional `vectorcraft-trace` vectors.

use crate::{
    Context,
    deck::{add_native_shape, alloc, blank, open, render_to, render_to_pages_overwrite},
    spec::NativeShape,
    string,
    vector_trace::{VectorizeSpec, trace_rgba_to_shapes},
};
use anyhow::{Context as _, Result, ensure};
use deckcraft_engine::{
    cmd::file,
    model::{
        self, Background, ColorRef, Fill, Shape, ShapeId, Xfrm,
        text::{Align, Anchor, AutoFit, BodyProps, Spacing},
    },
};
use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

/// Canonical zero-dependency pure-Rust slide builder SDK (Edition 2024).
pub const RESTYLE_SDK_TEMPLATE: &str = include_str!("restyle_sdk_template.rs");

/// Specification for restyling one or more slides of an existing `.pptx`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestyleSpec {
    /// Coordinate unit for `box` arrays on slides: `"pt"` (default, DeckCraft points e.g. 960×540)
    /// or `"px"` (requires `canvas_px: [w, h]` scaled linearly to the presentation's slide size).
    #[serde(default = "default_units")]
    pub units: String,
    #[serde(default)]
    pub canvas_px: Option<[f64; 2]>,
    /// When `true` (default), every non-empty source text shape on a restyled slide MUST appear
    /// in `texts` (unless explicitly listed in `drop_shape_indices`).
    #[serde(default = "default_true")]
    pub strict_text_preservation: bool,
    pub slides: Vec<RestyleSlideSpec>,
}

fn default_units() -> String {
    "pt".into()
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestyleSlideSpec {
    /// 1-based slide index in the source `.pptx`.
    pub slide_index: usize,
    /// Optional replacement full-bleed background image (workspace-relative PNG/JPEG/WebP).
    #[serde(default)]
    pub background: Option<String>,
    /// Optional solid background hex color (`#RRGGBB` or `RRGGBB`) when no background image is used.
    #[serde(default)]
    pub canvas_color: Option<String>,
    /// When `true` and `background` is omitted, retain any full-slide picture background from the source slide.
    #[serde(default)]
    pub preserve_source_background: bool,
    /// Native DrawingML shapes (cards, bars, dividers, arrows, custom Bezier `path`, etc.).
    #[serde(default)]
    pub shapes: Vec<NativeShape>,
    /// Optional local artwork crops (optionally vectorized into native `a:custGeom` via VectorCraft).
    #[serde(default)]
    pub artwork: Vec<RestyleArtwork>,
    /// Restyle placements for existing source text shapes (matched by `shape_index`).
    #[serde(default)]
    pub texts: Vec<RestyleTextPlacement>,
    /// Optional explicit source text shape indices intentionally omitted from this slide.
    #[serde(default)]
    pub drop_shape_indices: Vec<usize>,
    /// Optional additional brand-new text boxes (beyond preserved source shapes).
    #[serde(default)]
    pub extra_texts: Vec<RestyleExtraText>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestyleArtwork {
    pub id: String,
    /// Workspace-relative PNG/JPEG/WebP image path.
    pub image: String,
    #[serde(rename = "box")]
    pub bounds: [f64; 4],
    /// Optional `[x, y, w, h]` crop in source image pixels.
    #[serde(default)]
    pub crop_px: Option<[u32; 4]>,
    /// Optional `[x, y, w, h]` crop in slide points (mapped linearly to image pixels when `crop_px` is omitted).
    #[serde(default)]
    pub crop_pt: Option<[f64; 4]>,
    #[serde(default)]
    pub rotation: f64,
    #[serde(default)]
    pub z: Option<i32>,
    /// When `true` (default), turns uniform exterior border background transparent so cropped
    /// icons/line-art blend seamlessly onto tinted paper canvases without rectangular seams.
    #[serde(default = "default_true")]
    pub transparent_bg: bool,
    /// Optional `[x, y, w, h]` rectangles in slide points (e.g. overlapping source text boxes)
    /// smoothly inpainted out of the cropped image before composition.
    #[serde(default)]
    pub exclude_pt: Vec<[f64; 4]>,
    /// When enabled, traces the artwork into editable native OOXML `a:custGeom` shapes.
    #[serde(default)]
    pub vectorize: Option<VectorizeSpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestyleTextPlacement {
    /// 0-based shape index in the source slide's `shapes` array (from `extract_manuscript`).
    pub shape_index: usize,
    #[serde(rename = "box")]
    pub bounds: [f64; 4],
    #[serde(default)]
    pub size_pt: Option<f64>,
    /// Optional per-paragraph font size overrides (pt), matching paragraph order.
    #[serde(default)]
    pub para_sizes_pt: Vec<f64>,
    #[serde(default)]
    pub color: Option<String>,
    /// Optional per-paragraph color overrides (`#RRGGBB`), matching paragraph order.
    #[serde(default)]
    pub para_colors: Vec<String>,
    /// Optional color override applied specifically to runs that were already bold in the source.
    #[serde(default)]
    pub emphasis_color: Option<String>,
    #[serde(default)]
    pub bold: Option<bool>,
    /// Optional per-paragraph bold overrides, matching paragraph order.
    #[serde(default)]
    pub para_bolds: Vec<bool>,
    #[serde(default)]
    pub italic: Option<bool>,
    #[serde(default)]
    pub font: Option<String>,
    #[serde(default)]
    pub latin_font: Option<String>,
    #[serde(default)]
    pub align: Option<String>,
    #[serde(default)]
    pub anchor: Option<String>,
    #[serde(default)]
    pub wrap: Option<bool>,
    #[serde(default)]
    pub rotation: Option<f64>,
    #[serde(default)]
    pub line_spacing: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestyleExtraText {
    pub id: String,
    pub text: String,
    #[serde(rename = "box")]
    pub bounds: [f64; 4],
    #[serde(default = "default_size_pt")]
    pub size_pt: f64,
    #[serde(default = "default_ink")]
    pub color: String,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default = "default_font")]
    pub font: String,
    #[serde(default)]
    pub latin_font: Option<String>,
    #[serde(default = "default_align")]
    pub align: String,
    #[serde(default = "default_anchor")]
    pub anchor: String,
    #[serde(default)]
    pub wrap: bool,
    #[serde(default)]
    pub rotation: f64,
}

fn default_size_pt() -> f64 {
    14.0
}
fn default_ink() -> String {
    "1A1A1A".into()
}
fn default_font() -> String {
    "Noto Sans SC".into()
}
fn default_align() -> String {
    "left".into()
}
fn default_anchor() -> String {
    "middle".into()
}

pub(crate) fn is_cjk_font_name(name: &str) -> bool {
    let l = name.trim().to_ascii_lowercase();
    l.contains("noto sans sc")
        || l.contains("noto sans cjk")
        || l.contains("source han")
        || l.contains("pingfang")
        || l.contains("yahei")
        || l.contains("simhei")
        || l.contains("simsun")
        || l.contains("heiti")
        || l.contains("songti")
        || l.contains("kaiti")
        || l.contains("wenkai")
        || l.contains("biz ud")
        || l.contains("shippori")
        || l.contains("nanum")
}

fn fill_hex(fill: Option<&Fill>) -> Option<String> {
    match fill {
        Some(Fill::Solid { color }) => match color.base {
            model::style::ColorBase::Rgb { rgb }
            | model::style::ColorBase::System { last: rgb, .. } => {
                Some(format!("{:02X}{:02X}{:02X}", rgb.r, rgb.g, rgb.b))
            }
            _ => None,
        },
        _ => None,
    }
}

/// `pptx_tool` action `"extract_manuscript"`: open an existing `.pptx` with DeckCraft
/// and emit a complete structured manuscript (all text shapes, paragraphs, runs, boxes,
/// speaker notes, and optional rendered PNG previews).
pub fn extract_manuscript(ctx: &Context, r: &Value) -> Result<Value> {
    let input_path = ctx.path(string(r, "input")?)?;
    let doc = open(ctx, &input_path)?;
    let sw = doc.slide_size.width;
    let sh = doc.slide_size.height;

    let only_slide = r
        .get("slide_index")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let slim = r.get("slim").and_then(Value::as_bool).unwrap_or(false);
    if let Some(n) = only_slide {
        ensure!(
            n >= 1 && n <= doc.slides.len(),
            "slide_index {n} out of range 1..={}",
            doc.slides.len()
        );
    }

    let mut slides_out = Vec::with_capacity(doc.slides.len());
    let mut total_text_shapes = 0usize;
    let mut notes_slides = 0usize;

    for (s_idx, slide) in doc.slides.iter().enumerate() {
        if let Some(n) = only_slide
            && s_idx + 1 != n
        {
            continue;
        }
        let notes_text = slide.notes.text();
        if !notes_text.trim().is_empty() {
            notes_slides += 1;
        }
        let mut text_shapes = Vec::new();
        for (sh_idx, shape) in slide.shapes.iter().enumerate() {
            let Some(tb) = &shape.text else { continue };
            let full_text = tb.text();
            if full_text.trim().is_empty() {
                continue;
            }
            total_text_shapes += 1;
            let (bx, rot) = shape
                .xfrm
                .as_ref()
                .map(|x| ([x.x, x.y, x.w, x.h], x.rot))
                .unwrap_or(([0.0, 0.0, 0.0, 0.0], 0.0));
            let mut first_size: Option<f64> = None;
            let mut first_color: Option<String> = None;
            let mut first_bold: Option<bool> = None;
            let mut first_latin: Option<String> = None;
            let mut first_ea: Option<String> = None;
            let paras: Vec<Value> = tb
                .paragraphs
                .iter()
                .map(|p| {
                    let runs: Vec<Value> = p
                        .runs
                        .iter()
                        .map(|run| {
                            let col = fill_hex(run.props.fill.as_ref());
                            if !run.text.trim().is_empty() {
                                if first_size.is_none() {
                                    first_size = run.props.size;
                                }
                                if first_color.is_none() {
                                    first_color = col.clone();
                                }
                                if first_bold.is_none() {
                                    first_bold = run.props.bold;
                                }
                                if first_latin.is_none() {
                                    first_latin = run.props.font.clone();
                                }
                                if first_ea.is_none() {
                                    first_ea = run.props.font_ea.clone();
                                }
                            }
                            json!({
                                "text": run.text,
                                "bold": run.props.bold,
                                "italic": run.props.italic,
                                "size_pt": run.props.size,
                                "color": col,
                                "font": run.props.font,
                                "font_ea": run.props.font_ea
                            })
                        })
                        .collect();
                    json!({
                        "text": p.text(),
                        "runs": runs
                    })
                })
                .collect();
            if slim {
                let mut item = json!({
                    "shape_index": sh_idx,
                    "text": full_text
                });
                if tb.paragraphs.len() > 1 {
                    let p_texts: Vec<String> = tb.paragraphs.iter().map(|p| p.text()).collect();
                    item["paragraphs"] = json!(p_texts);
                }
                text_shapes.push(item);
            } else {
                text_shapes.push(json!({
                    "shape_index": sh_idx,
                    "shape_id": shape.id.0,
                    "name": shape.name,
                    "box_pt": bx.map(|v| (v * 100.0).round() / 100.0),
                    "rotation": rot,
                    "size_pt": first_size.map(|v| (v * 10.0).round() / 10.0),
                    "color": first_color,
                    "bold": first_bold,
                    "latin_font": first_latin,
                    "font_ea": first_ea,
                    "text": full_text,
                    "paragraphs": paras
                }));
            }
        }
        let has_background_image = slide.shapes.iter().any(|shape| {
            matches!(shape.kind, model::ShapeKind::Picture { .. })
                && shape
                    .xfrm
                    .as_ref()
                    .is_some_and(|x| x.w >= sw * 0.94 && x.h >= sh * 0.94)
        });
        slides_out.push(json!({
            "slide_index": s_idx + 1,
            "name": slide.name,
            "shape_count": slide.shapes.len(),
            "text_shape_count": text_shapes.len(),
            "has_notes": !notes_text.trim().is_empty(),
            "has_background_image": has_background_image,
            "notes": notes_text,
            "texts": text_shapes
        }));
    }

    let renders = if let Some(rdir) = r.get("render_dir").and_then(Value::as_str) {
        let w = crate::deck::width(r).unwrap_or(1376);
        Some(render_to(ctx, &doc, &input_path, &ctx.path(rdir)?, w)?)
    } else {
        None
    };

    let blank_renders = if let Some(bdir) = r.get("blank_render_dir").and_then(Value::as_str) {
        let w = crate::deck::width(r).unwrap_or(1376);
        let bdoc = blank(&doc);
        Some(render_to(ctx, &bdoc, &input_path, &ctx.path(bdir)?, w)?)
    } else {
        None
    };

    let manuscript = json!({
        "schema_version": 1,
        "engine_revision": crate::ENGINE_REV,
        "source": ctx.binding(&input_path)?,
        "slide_count": doc.slides.len(),
        "slide_size_pt": [sw, sh],
        "slide_size_in": [sw / 72.0, sh / 72.0],
        "total_text_shapes": total_text_shapes,
        "notes_slides": notes_slides,
        "slides": slides_out,
        "renders": renders,
        "blank_renders": blank_renders
    });

    if let Some(out_rel) = r.get("output").and_then(Value::as_str) {
        ctx.replace_json(ctx.path(out_rel)?, &manuscript)?;
    }
    Ok(manuscript)
}

/// `pptx_tool` action `"restyle"`: restyle an existing `.pptx` using DeckCraft +
/// optional VectorCraft tracing while preserving slide order, speaker notes, and
/// exact source text paragraphs/runs.
pub fn restyle(ctx: &Context, r: &Value) -> Result<Value> {
    let source_path = ctx.path(string(r, "source")?)?;
    let spec_path = ctx.path(string(r, "spec")?)?;
    let out_path = ctx.path(string(r, "output")?)?;

    let spec: RestyleSpec =
        serde_json::from_slice(&ctx.read(&spec_path)?).context("parse restyle spec JSON")?;
    let mut doc = open(ctx, &source_path)?;

    let (scale_x, scale_y) = if spec.units.eq_ignore_ascii_case("px") {
        let [cw, ch] = spec
            .canvas_px
            .context("restyle spec with units=\"px\" requires canvas_px: [w, h]")?;
        ensure!(cw > 0.0 && ch > 0.0, "canvas_px must be positive");
        (doc.slide_size.width / cw, doc.slide_size.height / ch)
    } else {
        (1.0, 1.0)
    };
    let uniform_scale = (scale_x + scale_y) * 0.5;

    // Capture original speaker notes text to verify lossless preservation after restyle.
    let orig_notes: Vec<String> = doc.slides.iter().map(|s| s.notes.text()).collect();

    let mut restyled_slides = 0usize;
    let mut preserved_text_boxes = 0usize;
    let mut emitted_shapes = 0usize;
    let mut vectorized_shapes = 0usize;
    let mut vectorize_truncated_paths = 0usize;

    for sspec in &spec.slides {
        ensure!(
            sspec.slide_index >= 1 && sspec.slide_index <= doc.slides.len(),
            "slide_index {} out of range 1..={}",
            sspec.slide_index,
            doc.slides.len()
        );
        let idx = sspec.slide_index - 1;
        let orig_shapes: Vec<Shape> = doc.slides[idx].shapes.clone();

        // Collect all non-empty source text shape indices for strict completeness check.
        let expected_text_indices: BTreeSet<usize> = orig_shapes
            .iter()
            .enumerate()
            .filter(|(_, sh)| sh.text.as_ref().is_some_and(|tb| !tb.is_empty()))
            .map(|(i, _)| i)
            .collect();
        let drop_set: BTreeSet<usize> = sspec.drop_shape_indices.iter().copied().collect();

        let mut seen_indices = BTreeSet::new();
        let mut placed_texts: BTreeMap<usize, Shape> = BTreeMap::new();
        for tp in &sspec.texts {
            ensure!(
                tp.shape_index < orig_shapes.len(),
                "slide {}: shape_index {} out of range (len {})",
                sspec.slide_index,
                tp.shape_index,
                orig_shapes.len()
            );
            ensure!(
                seen_indices.insert(tp.shape_index),
                "slide {}: duplicate placement for shape_index {}",
                sspec.slide_index,
                tp.shape_index
            );
            let mut sh = orig_shapes[tp.shape_index].clone();
            ensure!(
                sh.text.as_ref().is_some_and(|tb| !tb.is_empty()),
                "slide {}: shape_index {} has no text",
                sspec.slide_index,
                tp.shape_index
            );
            apply_restyle_to_text_shape(&mut sh, tp, scale_x, scale_y, sspec.slide_index)?;
            placed_texts.insert(tp.shape_index, sh);
        }

        if spec.strict_text_preservation {
            let missing: Vec<usize> = expected_text_indices
                .iter()
                .filter(|i| !seen_indices.contains(i) && !drop_set.contains(i))
                .copied()
                .collect();
            ensure!(
                missing.is_empty(),
                "slide {}: strict_text_preservation failed — missing source text shape_indices: {missing:?}",
                sspec.slide_index
            );
        }

        // Pre-load background image & media before mutating slide (needs `&mut doc`).
        let bg_media = if let Some(bg_rel) = &sspec.background {
            let bg_path = ctx.path(bg_rel)?;
            let bytes = ctx.read(&bg_path)?;
            let format = image::guess_format(&bytes)?;
            ensure!(
                matches!(
                    format,
                    image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
                ),
                "restyle background must be PNG/JPEG/WebP"
            );
            let media = doc
                .add_media(
                    &format!("restyle-s{:02}-bg", sspec.slide_index),
                    format.to_mime_type(),
                    bytes,
                )
                .ok_or_else(|| anyhow::anyhow!("media id exhausted"))?;
            Some(media)
        } else {
            None
        };

        // Pre-process artwork layers (either vectorize into NativeShape or register raster media).
        enum PreparedArt {
            Vectorized(Vec<NativeShape>),
            Picture {
                id: String,
                media: model::MediaId,
                bounds_pt: [f64; 4],
                rotation: f64,
            },
        }
        let mut prepared_art: Vec<(i32, usize, PreparedArt)> = Vec::new();
        for (a_idx, art) in sspec.artwork.iter().enumerate() {
            let img_path = ctx.path(&art.image)?;
            let img = crate::review::load_image(ctx, &img_path)?;
            let img_w = img.width();
            let img_h = img.height();
            let (crop_x0, crop_y0, cropped) = if let Some([cx, cy, cw, ch]) = art.crop_px {
                let x0 = cx.min(img_w.saturating_sub(1));
                let y0 = cy.min(img_h.saturating_sub(1));
                let w = cw.min(img_w - x0).max(1);
                let h = ch.min(img_h - y0).max(1);
                (x0, y0, img.crop_imm(x0, y0, w, h))
            } else if let Some([px, py, pw, ph]) = art.crop_pt {
                let sx = f64::from(img_w) / doc.slide_size.width.max(1.0);
                let sy = f64::from(img_h) / doc.slide_size.height.max(1.0);
                let x0 = ((px * sx).floor().max(0.0) as u32).min(img_w.saturating_sub(1));
                let y0 = ((py * sy).floor().max(0.0) as u32).min(img_h.saturating_sub(1));
                let w = ((pw * sx).ceil().max(1.0) as u32).min(img_w - x0).max(1);
                let h = ((ph * sy).ceil().max(1.0) as u32).min(img_h - y0).max(1);
                (x0, y0, img.crop_imm(x0, y0, w, h))
            } else {
                (0, 0, img)
            };
            let mut area = cropped.to_rgba8();
            if !art.exclude_pt.is_empty() {
                let sx = f64::from(img_w) / doc.slide_size.width.max(1.0);
                let sy = f64::from(img_h) / doc.slide_size.height.max(1.0);
                let cw = area.width() as usize;
                let ch = area.height() as usize;
                let mut excluded = vec![false; cw * ch];
                let mut any_excluded = false;
                for &[ex, ey, ew, eh] in &art.exclude_pt {
                    if ![ex, ey, ew, eh].iter().all(|v| v.is_finite()) || ew <= 0.0 || eh <= 0.0 {
                        continue;
                    }
                    let rx0 = ((ex * sx).floor().max(0.0) as u32).saturating_sub(2);
                    let ry0 = ((ey * sy).floor().max(0.0) as u32).saturating_sub(2);
                    let rx1 = (((ex + ew) * sx).ceil().max(1.0) as u32 + 2).min(img_w);
                    let ry1 = (((ey + eh) * sy).ceil().max(1.0) as u32 + 2).min(img_h);
                    let lx0 = rx0.max(crop_x0);
                    let ly0 = ry0.max(crop_y0);
                    let lx1 = rx1.min(crop_x0 + area.width());
                    let ly1 = ry1.min(crop_y0 + area.height());
                    for row in ly0..ly1 {
                        for col in lx0..lx1 {
                            excluded
                                [((row - crop_y0) as usize) * cw + ((col - crop_x0) as usize)] =
                                true;
                            any_excluded = true;
                        }
                    }
                }
                if any_excluded {
                    crate::source_artwork::inpaint_excluded_regions(&mut area, &excluded);
                }
            }
            let z = art.z.unwrap_or(0);
            if let Some(vspec) = &art.vectorize
                && vspec.is_enabled()
            {
                let (vw, vh) = area.dimensions();
                let traced = trace_rgba_to_shapes(
                    area.as_raw(),
                    vw,
                    vh,
                    art.bounds,
                    &format!("vec_{}", art.id),
                    &vspec.options(),
                    Some(z),
                )?;
                vectorize_truncated_paths += traced.truncated_paths;
                prepared_art.push((z, a_idx, PreparedArt::Vectorized(traced.shapes)));
            } else {
                if art.transparent_bg {
                    crate::source_artwork::strip_uniform_outer_background(&mut area);
                }
                let mut png_bytes = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgba8(area)
                    .write_to(&mut png_bytes, image::ImageFormat::Png)?;
                let media = doc
                    .add_media(
                        &format!("restyle-s{:02}-art-{}", sspec.slide_index, art.id),
                        "image/png",
                        png_bytes.into_inner(),
                    )
                    .ok_or_else(|| anyhow::anyhow!("media id exhausted"))?;
                prepared_art.push((
                    z,
                    a_idx,
                    PreparedArt::Picture {
                        id: art.id.clone(),
                        media,
                        bounds_pt: [
                            art.bounds[0] * scale_x,
                            art.bounds[1] * scale_y,
                            art.bounds[2] * scale_x,
                            art.bounds[3] * scale_y,
                        ],
                        rotation: art.rotation,
                    },
                ));
            }
        }

        // Build the restyled slide shape list cleanly (keeping slide.notes / layout / metadata!).
        let slide_w = doc.slide_size.width;
        let slide_h = doc.slide_size.height;
        let mut new_slide = (*doc.slides[idx]).clone();
        new_slide.shapes.clear();
        new_slide.show_master_shapes = false;

        if let Some(hex) = &sspec.canvas_color {
            let rgba = model::Rgba::from_hex(hex).context("invalid restyle canvas_color")?;
            new_slide.background = Some(Background::Fill {
                fill: Fill::solid(ColorRef::rgb(rgba)),
            });
        }
        if let Some(media) = bg_media {
            new_slide.shapes.push(Shape {
                id: ShapeId(alloc(&mut doc)?),
                name: format!("octos:restyle-bg:{:02}", sspec.slide_index),
                xfrm: Some(Xfrm::new(0.0, 0.0, slide_w, slide_h)),
                kind: model::ShapeKind::Picture {
                    fill: model::style::PictureFill {
                        media,
                        ..Default::default()
                    },
                },
                ..Default::default()
            });
        } else if sspec.preserve_source_background {
            for orig in &orig_shapes {
                if matches!(orig.kind, model::ShapeKind::Picture { .. })
                    && orig
                        .xfrm
                        .as_ref()
                        .is_some_and(|x| x.w >= slide_w * 0.94 && x.h >= slide_h * 0.94)
                {
                    let mut bg_sh = orig.clone();
                    bg_sh.id = ShapeId(alloc(&mut doc)?);
                    new_slide.shapes.push(bg_sh);
                    break;
                }
            }
        }

        // Paint shapes and artwork sorted by z-order.
        enum LayerItem<'a> {
            Shape(&'a NativeShape),
            Art(&'a PreparedArt),
        }
        let mut paint_order: Vec<(i32, usize, LayerItem<'_>)> = Vec::new();
        let mut seq = 0usize;
        for sh in &sspec.shapes {
            paint_order.push((sh.z.unwrap_or(-10), seq, LayerItem::Shape(sh)));
            seq += 1;
        }
        for (z, _, art) in &prepared_art {
            paint_order.push((*z, seq, LayerItem::Art(art)));
            seq += 1;
        }
        paint_order.sort_by_key(|(z, s, _)| (*z, *s));

        for (_, _, item) in paint_order {
            match item {
                LayerItem::Shape(sh) => {
                    add_native_shape(&mut doc, &mut new_slide, sh, uniform_scale)?;
                    emitted_shapes += 1;
                }
                LayerItem::Art(PreparedArt::Vectorized(vshapes)) => {
                    for vsh in vshapes {
                        add_native_shape(&mut doc, &mut new_slide, vsh, uniform_scale)?;
                        vectorized_shapes += 1;
                    }
                }
                LayerItem::Art(PreparedArt::Picture {
                    id,
                    media,
                    bounds_pt,
                    rotation,
                }) => {
                    let mut xfrm =
                        Xfrm::new(bounds_pt[0], bounds_pt[1], bounds_pt[2], bounds_pt[3]);
                    xfrm.rot = *rotation;
                    new_slide.shapes.push(Shape {
                        id: ShapeId(alloc(&mut doc)?),
                        name: format!("octos:artwork-layer:{id}"),
                        xfrm: Some(xfrm),
                        kind: model::ShapeKind::Picture {
                            fill: model::style::PictureFill {
                                media: *media,
                                ..Default::default()
                            },
                        },
                        ..Default::default()
                    });
                }
            }
        }

        // Append preserved source text shapes in exact original index order.
        for (_, mut sh) in placed_texts {
            sh.id = ShapeId(alloc(&mut doc)?);
            new_slide.shapes.push(sh);
            preserved_text_boxes += 1;
        }

        // Append any extra author-added text boxes.
        for et in &sspec.extra_texts {
            let sh = build_extra_text_shape(&mut doc, et, scale_x, scale_y)?;
            new_slide.shapes.push(sh);
        }

        doc.slides[idx] = Arc::new(new_slide);
        restyled_slides += 1;
    }

    // Verify speaker notes survived 100% identically across all slides.
    let preserved_notes_slides = doc
        .slides
        .iter()
        .zip(orig_notes.iter())
        .filter(|(s, orig)| s.notes.text() == **orig)
        .count();
    ensure!(
        preserved_notes_slides == doc.slides.len(),
        "speaker notes preservation check failed"
    );

    let full_bytes = file::save_bytes(&doc, "pptx")?;
    let verified_doc = crate::deck::open_bytes(&out_path, &full_bytes)?;
    ctx.replace_bytes(&out_path, &full_bytes)?;

    let blank_binding = if let Some(b_rel) = r.get("blank_output").and_then(Value::as_str) {
        let b_path = ctx.path(b_rel)?;
        let b_bytes = file::save_bytes(&blank(&doc), "pptx")?;
        ctx.replace_bytes(&b_path, &b_bytes)?;
        Some(ctx.binding(&b_path)?)
    } else {
        None
    };

    let mut renders = if let Some(rdir) = r.get("render_dir").and_then(Value::as_str) {
        let w = crate::deck::width(r).unwrap_or(1376);
        let render_pages: Option<Vec<usize>> = r
            .get("render_pages")
            .or_else(|| r.get("page_numbers"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_u64)
                    .map(|n| n as usize)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        Some(render_to_pages_overwrite(
            ctx,
            &verified_doc,
            &out_path,
            &ctx.path(rdir)?,
            w,
            render_pages.as_deref(),
        )?)
    } else {
        None
    };

    let view_width = r
        .get("view_width")
        .and_then(Value::as_u64)
        .map(|v| (v as u32).clamp(320, 2400))
        .unwrap_or(1200);
    let mut view_jpg_out: Option<String> = None;
    if let (Some(vj_rel), Some(rdir)) = (
        r.get("view_jpg").and_then(Value::as_str),
        r.get("render_dir").and_then(Value::as_str),
    ) && let Some(first_slide) = spec.slides.first()
    {
        let png_path = ctx.path(format!("{rdir}/slide-{:03}.png", first_slide.slide_index))?;
        if png_path.exists() {
            let rgb = image::load_from_memory(&ctx.read(&png_path)?)
                .context("decode rendered slide PNG for view_jpg")?
                .to_rgb8();
            let resized = resize_rgb_to_width(&rgb, view_width);
            let bytes = encode_jpeg(&resized, 85)?;
            let out_vj = ctx.path(vj_rel)?;
            ctx.replace_bytes(&out_vj, &bytes)?;
            view_jpg_out = Some(vj_rel.to_string());
        }
    }
    if let (Some(vdir_rel), Some(rdir)) = (
        r.get("view_dir").and_then(Value::as_str),
        r.get("render_dir").and_then(Value::as_str),
    ) {
        for sspec in &spec.slides {
            let png_path = ctx.path(format!("{rdir}/slide-{:03}.png", sspec.slide_index))?;
            if png_path.exists() {
                let rgb = image::load_from_memory(&ctx.read(&png_path)?)
                    .context("decode rendered slide PNG for view_dir")?
                    .to_rgb8();
                let resized = resize_rgb_to_width(&rgb, view_width);
                let bytes = encode_jpeg(&resized, 85)?;
                let out_vj = ctx.path(format!("{vdir_rel}/view-{:03}.jpg", sspec.slide_index))?;
                ctx.replace_bytes(&out_vj, &bytes)?;
            }
        }
    }

    let slide_size_pt = [
        verified_doc.slide_size.width,
        verified_doc.slide_size.height,
    ];
    let mut audits = Vec::with_capacity(spec.slides.len());
    for sspec in &spec.slides {
        audits.push(audit_restyle_slide(
            ctx,
            &verified_doc,
            sspec,
            slide_size_pt,
            scale_x,
            scale_y,
        )?);
    }

    let mut visual_diff_out: Option<Value> = None;
    let mut compare_jpg_out: Option<String> = None;
    if let (Some(ref_rel), Some(rdir)) = (
        r.get("reference").and_then(Value::as_str),
        r.get("render_dir").and_then(Value::as_str),
    ) && let Some(first_slide) = spec.slides.first()
    {
        let ref_path = ctx.path(ref_rel)?;
        let png_path = ctx.path(format!("{rdir}/slide-{:03}.png", first_slide.slide_index))?;
        if ref_path.exists() && png_path.exists() {
            let ref_rgb = image::load_from_memory(&ctx.read(&ref_path)?)
                .context("decode reference image for restyle compare")?
                .to_rgb8();
            let ren_rgb = image::load_from_memory(&ctx.read(&png_path)?)
                .context("decode rendered slide PNG for restyle compare")?
                .to_rgb8();
            visual_diff_out = Some(compute_quadrant_diff(&ref_rgb, &ren_rgb));
            if let Some(cmp_rel) = r.get("compare_jpg").and_then(Value::as_str) {
                let cmp_bytes = render_side_by_side_compare(&ref_rgb, &ren_rgb, 680)?;
                let out_cmp = ctx.path(cmp_rel)?;
                ctx.replace_bytes(&out_cmp, &cmp_bytes)?;
                compare_jpg_out = Some(cmp_rel.to_string());
            }
        }
    }

    let compact = r.get("compact").and_then(Value::as_bool).unwrap_or(false);
    if compact && let Some(Value::Object(map)) = &mut renders {
        map.remove("fonts");
    }

    Ok(json!({
        "status": "restyled",
        "engine_revision": crate::ENGINE_REV,
        "source": ctx.binding(&source_path)?,
        "output": ctx.binding(&out_path)?,
        "blank_output": blank_binding,
        "slide_count": verified_doc.slides.len(),
        "restyled_slides": restyled_slides,
        "preserved_text_boxes": preserved_text_boxes,
        "preserved_notes_slides": preserved_notes_slides,
        "native_shapes": emitted_shapes,
        "vectorized_shapes": vectorized_shapes,
        "vectorize_truncated_paths": vectorize_truncated_paths,
        "view_jpg": view_jpg_out,
        "compare_jpg": compare_jpg_out,
        "visual_diff": visual_diff_out,
        "audits": audits,
        "renders": renders
    }))
}

fn apply_restyle_to_text_shape(
    sh: &mut Shape,
    tp: &RestyleTextPlacement,
    scale_x: f64,
    scale_y: f64,
    slide_index: usize,
) -> Result<()> {
    let mut xfrm = Xfrm::new(
        tp.bounds[0] * scale_x,
        tp.bounds[1] * scale_y,
        (tp.bounds[2] * scale_x).max(2.0),
        (tp.bounds[3] * scale_y).max(2.0),
    );
    if let Some(rot) = tp.rotation {
        xfrm.rot = rot;
    } else if let Some(old) = &sh.xfrm {
        xfrm.rot = old.rot;
    }
    sh.name = format!("octos:text:s{slide_index:02}_{:03}", tp.shape_index);
    sh.xfrm = Some(xfrm);
    sh.geom = model::Geom::preset("rect");
    sh.fill = Some(Fill::None);
    sh.line = Some(model::Line {
        fill: Some(Fill::None),
        ..Default::default()
    });
    sh.style = None;
    sh.text_box = true;

    let base_color = tp
        .color
        .as_deref()
        .map(|h| model::Rgba::from_hex(h).context("invalid restyle text color"))
        .transpose()?;
    let em_color = tp
        .emphasis_color
        .as_deref()
        .map(|h| model::Rgba::from_hex(h).context("invalid restyle emphasis_color"))
        .transpose()?;

    let para_colors: Vec<Option<model::Rgba>> = tp
        .para_colors
        .iter()
        .map(|h| model::Rgba::from_hex(h))
        .collect();

    if let Some(tb) = &mut sh.text {
        tb.body = BodyProps {
            inset_l: Some(0.0),
            inset_t: Some(0.0),
            inset_r: Some(0.0),
            inset_b: Some(0.0),
            anchor: Some(match tp.anchor.as_deref().unwrap_or("middle") {
                "top" => Anchor::Top,
                "bottom" => Anchor::Bottom,
                _ => Anchor::Middle,
            }),
            wrap: Some(tp.wrap.unwrap_or(true)),
            autofit: Some(AutoFit::None),
            ..Default::default()
        };
        for (pi, p) in tb.paragraphs.iter_mut().enumerate() {
            if let Some(al) = tp.align.as_deref() {
                p.props.align = Some(match al {
                    "center" => Align::Center,
                    "right" => Align::Right,
                    "justify" => Align::Justify,
                    _ => Align::Left,
                });
            }
            if let Some(ls) = tp.line_spacing
                && ls.is_finite()
                && ls > 0.0
            {
                p.props.line_spacing = Some(Spacing::Pct(ls));
            }
            let p_size = tp
                .para_sizes_pt
                .get(pi)
                .copied()
                .filter(|v| v.is_finite() && *v > 0.0)
                .or(tp.size_pt);
            let p_bold = tp.para_bolds.get(pi).copied().or(tp.bold);
            let p_color = para_colors.get(pi).copied().flatten().or(base_color);
            for run in &mut p.runs {
                let was_bold = run.props.bold == Some(true);
                if let Some(b) = p_bold {
                    run.props.bold = Some(b);
                }
                if let Some(i) = tp.italic {
                    run.props.italic = Some(i);
                }
                if let Some(sz) = p_size
                    && sz.is_finite()
                    && sz > 0.0
                {
                    run.props.size = Some(sz.clamp(5.0, 200.0));
                }
                if let Some(c) = em_color
                    .filter(|_| was_bold && p_bold.is_none())
                    .or(p_color)
                {
                    run.props.fill = Some(Fill::solid(ColorRef::rgb(c)));
                }
                if let Some(lf) = &tp.latin_font {
                    run.props.font = Some(lf.clone());
                }
                if let Some(f) = &tp.font {
                    if is_cjk_font_name(f) {
                        if tp.latin_font.is_none() {
                            let keep_existing_latin =
                                run.props.font.as_deref().is_some_and(|cur| {
                                    !cur.trim().is_empty() && !is_cjk_font_name(cur)
                                });
                            if !keep_existing_latin {
                                run.props.font = Some("Inter".to_string());
                            }
                        }
                        run.props.font_ea = Some(f.clone());
                        run.props.font_cs = Some(f.clone());
                    } else {
                        if tp.latin_font.is_none() {
                            run.props.font = Some(f.clone());
                        }
                        if run.props.font_ea.is_none() {
                            run.props.font_ea = Some("Noto Sans SC".to_string());
                        }
                        if run.props.font_cs.is_none() {
                            run.props.font_cs = Some("Noto Sans SC".to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn build_extra_text_shape(
    doc: &mut model::Presentation,
    et: &RestyleExtraText,
    scale_x: f64,
    scale_y: f64,
) -> Result<Shape> {
    let mut xfrm = Xfrm::new(
        et.bounds[0] * scale_x,
        et.bounds[1] * scale_y,
        (et.bounds[2] * scale_x).max(2.0),
        (et.bounds[3] * scale_y).max(2.0),
    );
    xfrm.rot = et.rotation;
    let color = model::Rgba::from_hex(&et.color).context("invalid extra_text color")?;
    let mut tb = model::TextBody::from_text(&et.text);
    tb.body = BodyProps {
        inset_l: Some(0.0),
        inset_t: Some(0.0),
        inset_r: Some(0.0),
        inset_b: Some(0.0),
        anchor: Some(match et.anchor.as_str() {
            "top" => Anchor::Top,
            "bottom" => Anchor::Bottom,
            _ => Anchor::Middle,
        }),
        wrap: Some(et.wrap),
        autofit: Some(AutoFit::None),
        ..Default::default()
    };
    let latin = et.latin_font.clone().unwrap_or_else(|| {
        if is_cjk_font_name(&et.font) {
            "Inter".to_string()
        } else {
            et.font.clone()
        }
    });
    let rprops = model::text::RunProps {
        font: Some(latin),
        font_ea: Some(et.font.clone()),
        font_cs: Some(et.font.clone()),
        size: Some(et.size_pt.clamp(5.0, 200.0)),
        bold: Some(et.bold),
        italic: Some(et.italic),
        fill: Some(Fill::solid(ColorRef::rgb(color))),
        ..Default::default()
    };
    for p in &mut tb.paragraphs {
        p.props.align = Some(match et.align.as_str() {
            "center" => Align::Center,
            "right" => Align::Right,
            "justify" => Align::Justify,
            _ => Align::Left,
        });
        p.def_props = rprops.clone();
        p.end_props = rprops.clone();
        for run in &mut p.runs {
            run.props = rprops.clone();
        }
    }
    Ok(Shape {
        id: ShapeId(alloc(doc)?),
        name: format!("octos:text:extra:{}", et.id),
        xfrm: Some(xfrm),
        text_box: true,
        text: Some(tb),
        fill: Some(Fill::None),
        line: Some(model::Line {
            fill: Some(Fill::None),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn estimate_corner_paper_rgb(img: &RgbImage) -> [i32; 3] {
    let (w, h) = img.dimensions();
    let bw = 20.min(w);
    let bh = 20.min(h);
    let mut rs = Vec::new();
    let mut gs = Vec::new();
    let mut bs = Vec::new();
    let corners = [
        (0, 0),
        (w.saturating_sub(bw), 0),
        (0, h.saturating_sub(bh)),
        (w.saturating_sub(bw), h.saturating_sub(bh)),
    ];
    for (ox, oy) in corners {
        for y in oy..(oy + bh).min(h) {
            for x in ox..(ox + bw).min(w) {
                let p = img.get_pixel(x, y);
                rs.push(i32::from(p[0]));
                gs.push(i32::from(p[1]));
                bs.push(i32::from(p[2]));
            }
        }
    }
    if rs.is_empty() {
        return [245, 242, 238];
    }
    rs.sort_unstable();
    gs.sort_unstable();
    bs.sort_unstable();
    let mid = rs.len() / 2;
    [rs[mid], gs[mid], bs[mid]]
}

/// Pure-Rust connected-component bounding-box detector for pre-drawn line-art icons
/// on a blank plate image, returning `[x, y, w, h]` boxes in slide points.
pub fn detect_blank_clusters(
    img: &RgbImage,
    slide_size_pt: [f64; 2],
    pad_px: usize,
) -> Vec<[f64; 4]> {
    let (w, h) = img.dimensions();
    let sw = (w as usize) / 4;
    let sh = (h as usize) / 4;
    if sw == 0 || sh == 0 {
        return Vec::new();
    }
    let bg = estimate_corner_paper_rgb(img);
    let mut small = vec![false; sw * sh];
    for sy in 0..sh {
        for sx in 0..sw {
            let mut hit = false;
            for dy in 0..4 {
                for dx in 0..4 {
                    let p = img.get_pixel((sx * 4 + dx) as u32, (sy * 4 + dy) as u32);
                    let dist = (i32::from(p[0]) - bg[0]).abs()
                        + (i32::from(p[1]) - bg[1]).abs()
                        + (i32::from(p[2]) - bg[2]).abs();
                    if dist > 45 {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    break;
                }
            }
            small[sy * sw + sx] = hit;
        }
    }
    let rad = (pad_px / 4).max(1) as isize;
    let mut dil = vec![false; sw * sh];
    for sy in 0..sh {
        for sx in 0..sw {
            if !small[sy * sw + sx] {
                continue;
            }
            for dy in -rad..=rad {
                let ny = sy as isize + dy;
                if ny < 0 || ny >= sh as isize {
                    continue;
                }
                for dx in -rad..=rad {
                    let nx = sx as isize + dx;
                    if nx < 0 || nx >= sw as isize {
                        continue;
                    }
                    dil[ny as usize * sw + nx as usize] = true;
                }
            }
        }
    }
    let mut vis = vec![false; sw * sh];
    let mut boxes = Vec::new();
    let mut q = VecDeque::new();
    let scale_x = slide_size_pt[0] / f64::from(w);
    let scale_y = slide_size_pt[1] / f64::from(h);
    for sy in 0..sh {
        for sx in 0..sw {
            let idx = sy * sw + sx;
            if !dil[idx] || vis[idx] {
                continue;
            }
            vis[idx] = true;
            q.push_back((sy, sx));
            let (mut y0, mut y1, mut x0, mut x1, mut cnt) = (sy, sy, sx, sx, 0usize);
            while let Some((cy, cx)) = q.pop_front() {
                cnt += 1;
                y0 = y0.min(cy);
                y1 = y1.max(cy);
                x0 = x0.min(cx);
                x1 = x1.max(cx);
                for (ny, nx) in [
                    (cy.wrapping_sub(1), cx),
                    (cy + 1, cx),
                    (cy, cx.wrapping_sub(1)),
                    (cy, cx + 1),
                ] {
                    if ny < sh && nx < sw {
                        let nidx = ny * sw + nx;
                        if dil[nidx] && !vis[nidx] {
                            vis[nidx] = true;
                            q.push_back((ny, nx));
                        }
                    }
                }
            }
            if cnt >= 12 {
                let bx = ((x0 * 4) as f64 * scale_x * 10.0).round() / 10.0;
                let by = ((y0 * 4) as f64 * scale_y * 10.0).round() / 10.0;
                let bw = (((x1 - x0 + 1) * 4) as f64 * scale_x * 10.0).round() / 10.0;
                let bh = (((y1 - y0 + 1) * 4) as f64 * scale_y * 10.0).round() / 10.0;
                boxes.push([bx, by, bw, bh]);
            }
        }
    }
    boxes.sort_by(|a, b| {
        let ra = (a[1] / 40.0).round() as i64;
        let rb = (b[1] / 40.0).round() as i64;
        ra.cmp(&rb)
            .then_with(|| a[0].partial_cmp(&b[0]).unwrap_or(std::cmp::Ordering::Equal))
    });
    boxes
}

/// `pptx_tool` action `"blank_clusters"`: pure-Rust line-art bounding-box extraction
/// on a blank background plate.
pub fn blank_clusters(ctx: &Context, r: &Value) -> Result<Value> {
    let img_path = ctx.path(string(r, "image")?)?;
    let slide_size_pt = r
        .get("slide_size_pt")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .and_then(|a| Some([a[0].as_f64()?, a[1].as_f64()?]))
        .unwrap_or([960.0, 540.0]);
    let pad_px = r.get("pad_px").and_then(Value::as_u64).unwrap_or(8) as usize;
    let rgb = image::load_from_memory(&ctx.read(&img_path)?)
        .context("decode blank plate image")?
        .to_rgb8();
    let clusters = detect_blank_clusters(&rgb, slide_size_pt, pad_px);
    Ok(json!({
        "image": ctx.binding(&img_path)?,
        "slide_size_pt": slide_size_pt,
        "count": clusters.len(),
        "clusters": clusters
    }))
}

fn char_advance_pt(ch: char, size_pt: f64) -> f64 {
    if ch.is_ascii_whitespace() {
        size_pt * 0.32
    } else if ch.is_ascii() {
        if ch.is_ascii_uppercase() || matches!(ch, 'W' | 'M' | '%' | '$') {
            size_pt * 0.62
        } else if matches!(
            ch,
            'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '|' | '!' | '1'
        ) {
            size_pt * 0.34
        } else {
            size_pt * 0.54
        }
    } else {
        // CJK / full-width glyphs
        size_pt * 1.02
    }
}

fn estimate_text_fit(
    paragraphs: &[String],
    tp: &RestyleTextPlacement,
    bx: [f64; 4],
    default_size: f64,
    rot_deg: f64,
) -> Option<Value> {
    let rot_vertical = (rot_deg.abs() % 180.0 - 90.0).abs() < 30.0;
    let eff_w = if rot_vertical { bx[3] } else { bx[2] }.max(1.0);
    let eff_h = if rot_vertical { bx[2] } else { bx[3] }.max(1.0);
    let wrap = tp.wrap.unwrap_or(true);
    let base_sz = tp.size_pt.unwrap_or(default_size).clamp(5.0, 200.0);
    let line_spacing = tp.line_spacing.unwrap_or(1.15).clamp(0.9, 2.2);

    let mut total_h = 0.0f64;
    let mut max_para_w = 0.0f64;
    let mut total_chars = 0usize;
    for (p_idx, para) in paragraphs.iter().enumerate() {
        let trimmed = para.trim();
        if trimmed.is_empty() {
            continue;
        }
        let sz = tp.para_sizes_pt.get(p_idx).copied().unwrap_or(base_sz);
        let para_w: f64 = trimmed.chars().map(|c| char_advance_pt(c, sz)).sum();
        max_para_w = max_para_w.max(para_w);
        total_chars += trimmed.chars().count();
        let lines = if wrap {
            (para_w / eff_w).ceil().max(1.0)
        } else {
            1.0
        };
        total_h += lines * sz * line_spacing;
    }

    if total_chars == 0 {
        return None;
    }
    if !wrap && max_para_w > eff_w * 1.12 {
        return Some(json!({
            "shape_index": tp.shape_index,
            "kind": "overflow_w",
            "est_w": (max_para_w * 10.0).round() / 10.0,
            "box_w": (eff_w * 10.0).round() / 10.0,
            "box": bx
        }));
    }
    if wrap
        && !rot_vertical
        && total_chars >= 6
        && max_para_w > 4.0 * base_sz
        && eff_w < 3.4 * base_sz
    {
        return Some(json!({
            "shape_index": tp.shape_index,
            "kind": "cramped_wrap",
            "box_w": (eff_w * 10.0).round() / 10.0,
            "size_pt": base_sz,
            "box": bx
        }));
    }
    if total_h > eff_h * 1.18 {
        return Some(json!({
            "shape_index": tp.shape_index,
            "kind": "overflow_h",
            "est_h": (total_h * 10.0).round() / 10.0,
            "box_h": (eff_h * 10.0).round() / 10.0,
            "box": bx
        }));
    }
    None
}

fn parse_path_segments(
    d: &str,
    bx: f64,
    by: f64,
    scale_x: f64,
    scale_y: f64,
) -> Vec<([f64; 2], [f64; 2])> {
    let tokens: Vec<&str> = d.split_whitespace().collect();
    let mut segs = Vec::new();
    let mut cur: Option<[f64; 2]> = None;
    let mut i = 0usize;
    while i < tokens.len() {
        match tokens[i] {
            "M" | "L" if i + 2 < tokens.len() => {
                if let (Ok(x), Ok(y)) = (tokens[i + 1].parse::<f64>(), tokens[i + 2].parse::<f64>())
                {
                    let pt = [bx + x * scale_x, by + y * scale_y];
                    if tokens[i] == "L"
                        && let Some(prev) = cur
                    {
                        segs.push((prev, pt));
                    }
                    cur = Some(pt);
                }
                i += 3;
            }
            _ => i += 1,
        }
    }
    segs
}

/// Liang-Barsky clipped segment length inside axis-aligned rectangle `[rx, ry, rw, rh]`.
fn segment_rect_clip_len(p0: [f64; 2], p1: [f64; 2], rect: [f64; 4]) -> f64 {
    let dx = p1[0] - p0[0];
    let dy = p1[1] - p0[1];
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    let checks = [
        (-dx, p0[0] - rect[0]),
        (dx, (rect[0] + rect[2]) - p0[0]),
        (-dy, p0[1] - rect[1]),
        (dy, (rect[1] + rect[3]) - p0[1]),
    ];
    for (p, q) in checks {
        if p.abs() < 1e-9 {
            if q < 0.0 {
                return 0.0;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                if t > t1 {
                    return 0.0;
                }
                t0 = t0.max(t);
            } else {
                if t < t0 {
                    return 0.0;
                }
                t1 = t1.min(t);
            }
        }
    }
    if t1 <= t0 {
        return 0.0;
    }
    let dt = t1 - t0;
    (dx * dx + dy * dy).sqrt() * dt
}

fn dark_ink_stats(rgb: &RgbImage, paper: [i32; 3], b: [f64; 4], sw: f64, sh: f64) -> (u64, f64) {
    let (bw, bh) = rgb.dimensions();
    let x0 = ((b[0] * f64::from(bw) / sw).floor() as i64).clamp(0, i64::from(bw)) as u32;
    let x1 = (((b[0] + b[2]) * f64::from(bw) / sw).ceil() as i64).clamp(0, i64::from(bw)) as u32;
    let y0 = ((b[1] * f64::from(bh) / sh).floor() as i64).clamp(0, i64::from(bh)) as u32;
    let y1 = (((b[1] + b[3]) * f64::from(bh) / sh).ceil() as i64).clamp(0, i64::from(bh)) as u32;
    if x1 <= x0 || y1 <= y0 {
        return (0, 0.0);
    }
    let mut dark = 0u64;
    let total = u64::from(x1 - x0) * u64::from(y1 - y0);
    for py in y0..y1 {
        for px in x0..x1 {
            let p = rgb.get_pixel(px, py);
            let dist = (i32::from(p[0]) - paper[0]).abs()
                + (i32::from(p[1]) - paper[1]).abs()
                + (i32::from(p[2]) - paper[2]).abs();
            if dist > 55 {
                dark += 1;
            }
        }
    }
    (dark, dark as f64 / total.max(1) as f64)
}

fn audit_restyle_slide(
    ctx: &Context,
    verified_doc: &model::Presentation,
    sspec: &RestyleSlideSpec,
    slide_size_pt: [f64; 2],
    scale_x: f64,
    scale_y: f64,
) -> Result<Value> {
    let [sw, sh] = slide_size_pt;
    let mut overlaps = Vec::new();
    let mut oob = Vec::new();
    let boxes: Vec<(usize, [f64; 4])> = sspec
        .texts
        .iter()
        .map(|t| {
            (
                t.shape_index,
                [
                    t.bounds[0] * scale_x,
                    t.bounds[1] * scale_y,
                    t.bounds[2] * scale_x,
                    t.bounds[3] * scale_y,
                ],
            )
        })
        .collect();

    for (i, &(idx_a, a)) in boxes.iter().enumerate() {
        if a[0] < -0.5 || a[1] < -0.5 || a[0] + a[2] > sw + 0.5 || a[1] + a[3] > sh + 0.5 {
            oob.push(json!([idx_a, a]));
        }
        for &(idx_b, b) in &boxes[i + 1..] {
            let ix = ((a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0])).max(0.0);
            let iy = ((a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1])).max(0.0);
            let inter = ix * iy;
            let min_a = (a[2] * a[3]).min(b[2] * b[3]).max(1.0);
            let frac = inter / min_a;
            if frac > 0.08 {
                overlaps.push(json!([idx_a, idx_b, (frac * 100.0).round() / 100.0]));
            }
        }
    }

    // 1. Text overflow & cramped vertical-wrap audit using actual preserved slide text
    let mut text_overflows = Vec::new();
    if let Some(slide) = verified_doc.slides.get(sspec.slide_index - 1) {
        let prefix = format!("octos:text:s{:02}_", sspec.slide_index);
        let mut by_idx: BTreeMap<usize, (Vec<String>, f64, f64)> = BTreeMap::new();
        for shape in &slide.shapes {
            if let Some(rest) = shape.name.strip_prefix(&prefix)
                && let Ok(sh_idx) = rest.parse::<usize>()
                && let Some(tb) = &shape.text
            {
                let paras: Vec<String> = tb.paragraphs.iter().map(|p| p.text()).collect();
                let def_sz = tb
                    .paragraphs
                    .iter()
                    .flat_map(|p| p.runs.iter())
                    .find_map(|r| r.props.size)
                    .unwrap_or(11.0);
                let rot = shape.xfrm.as_ref().map(|x| x.rot).unwrap_or(0.0);
                by_idx.insert(sh_idx, (paras, def_sz, rot));
            }
        }
        for tp in &sspec.texts {
            if let Some((paras, def_sz, rot)) = by_idx.get(&tp.shape_index) {
                let bx = [
                    tp.bounds[0] * scale_x,
                    tp.bounds[1] * scale_y,
                    tp.bounds[2] * scale_x,
                    tp.bounds[3] * scale_y,
                ];
                if let Some(issue) = estimate_text_fit(paras, tp, bx, *def_sz, *rot) {
                    text_overflows.push(issue);
                }
            }
        }
    }

    // 2. Stroke path (arcs / arrows / segments) colliding with text interiors
    let mut shape_hits_text = Vec::new();
    for shp in &sspec.shapes {
        let no_fill = matches!(
            shp.color.trim().to_ascii_lowercase().as_str(),
            "" | "none" | "transparent"
        );
        if !no_fill {
            continue;
        }
        let Some(d) = &shp.path else { continue };
        let segs = parse_path_segments(
            d,
            shp.bounds[0] * scale_x,
            shp.bounds[1] * scale_y,
            scale_x,
            scale_y,
        );
        if segs.is_empty() {
            continue;
        }
        for &(t_idx, tb) in &boxes {
            if tb[2] < 6.0 || tb[3] < 6.0 {
                continue;
            }
            let inset_rect = [tb[0] + 2.0, tb[1] + 2.0, tb[2] - 4.0, tb[3] - 4.0];
            let mut hit_len = 0.0f64;
            for &(p0, p1) in &segs {
                hit_len += segment_rect_clip_len(p0, p1, inset_rect);
            }
            if hit_len >= 6.0 {
                shape_hits_text.push(json!([shp.id, t_idx, (hit_len * 10.0).round() / 10.0]));
            }
        }
    }

    // 3. Blank-plate dark-ink collisions (for both text boxes AND opaque filled shapes!)
    let mut ink_hits = Vec::new();
    let mut opaque_artwork_covers = Vec::new();
    if let Some(bg_rel) = &sspec.background {
        let bg_path = ctx.path(bg_rel)?;
        if bg_path.exists() {
            let rgb = image::load_from_memory(&ctx.read(&bg_path)?)
                .context("decode background plate for ink audit")?
                .to_rgb8();
            let paper = estimate_corner_paper_rgb(&rgb);
            let clusters = detect_blank_clusters(&rgb, [sw, sh], 8);
            for &(idx, b) in &boxes {
                let (_, frac) = dark_ink_stats(&rgb, paper, b, sw, sh);
                if frac > 0.04 {
                    ink_hits.push(json!([idx, (frac * 1000.0).round() / 1000.0, b]));
                }
            }
            for shp in &sspec.shapes {
                let no_fill = matches!(
                    shp.color.trim().to_ascii_lowercase().as_str(),
                    "" | "none" | "transparent"
                );
                if no_fill {
                    continue;
                }
                let b = [
                    shp.bounds[0] * scale_x,
                    shp.bounds[1] * scale_y,
                    shp.bounds[2] * scale_x,
                    shp.bounds[3] * scale_y,
                ];
                let (dark_px, frac) = dark_ink_stats(&rgb, paper, b, sw, sh);
                let covered_cluster = clusters.iter().find(|c| {
                    let ix = ((b[0] + b[2]).min(c[0] + c[2]) - b[0].max(c[0])).max(0.0);
                    let iy = ((b[1] + b[3]).min(c[1] + c[3]) - b[1].max(c[1])).max(0.0);
                    let area = (c[2] * c[3]).max(1.0);
                    (ix * iy) / area >= 0.30
                });
                if (dark_px >= 120 && frac > 0.035) || (dark_px >= 120 && covered_cluster.is_some())
                {
                    opaque_artwork_covers.push(json!([
                        shp.id,
                        (frac * 1000.0).round() / 1000.0,
                        b
                    ]));
                }
            }
        }
    }

    Ok(json!({
        "slide_index": sspec.slide_index,
        "text_overlaps": overlaps,
        "out_of_bounds": oob,
        "text_overflow": text_overflows,
        "shape_hits_text": shape_hits_text,
        "opaque_artwork_covers": opaque_artwork_covers,
        "blank_ink_collisions": ink_hits
    }))
}

fn compute_quadrant_diff(ref_rgb: &RgbImage, ren_rgb: &RgbImage) -> Value {
    let (w, h) = (640u32, 360u32);
    let a = image::imageops::resize(ref_rgb, w, h, FilterType::Triangle);
    let b = image::imageops::resize(ren_rgb, w, h, FilterType::Triangle);
    let mut quad_diff = [0u64; 4];
    let mut quad_tot = [0u64; 4];
    for y in 0..h {
        let qy = usize::from(y >= h / 2);
        for x in 0..w {
            let qx = usize::from(x >= w / 2);
            let qi = qy * 2 + qx;
            quad_tot[qi] += 1;
            let pa = a.get_pixel(x, y);
            let pb = b.get_pixel(x, y);
            let l1 = (i32::from(pa[0]) - i32::from(pb[0])).abs()
                + (i32::from(pa[1]) - i32::from(pb[1])).abs()
                + (i32::from(pa[2]) - i32::from(pb[2])).abs();
            if l1 > 48 {
                quad_diff[qi] += 1;
            }
        }
    }
    let tot_d: u64 = quad_diff.iter().sum();
    let tot_p: u64 = quad_tot.iter().sum();
    let pct = |d: u64, t: u64| ((d as f64 * 1000.0 / t.max(1) as f64).round()) / 10.0;
    json!({
        "mismatch_pct": pct(tot_d, tot_p),
        "quadrants_pct": {
            "tl": pct(quad_diff[0], quad_tot[0]),
            "tr": pct(quad_diff[1], quad_tot[1]),
            "bl": pct(quad_diff[2], quad_tot[2]),
            "br": pct(quad_diff[3], quad_tot[3])
        }
    })
}

fn render_side_by_side_compare(
    ref_rgb: &RgbImage,
    ren_rgb: &RgbImage,
    cell_w: u32,
) -> Result<Vec<u8>> {
    let cell_h = ((u64::from(cell_w) * 9) / 16).max(1) as u32;
    let pad = 12u32;
    let hdr_h = 34u32;
    let total_w = pad + 2 * (cell_w + pad);
    let total_h = hdr_h + cell_h + pad;
    let mut canvas = RgbImage::from_pixel(total_w, total_h, Rgb([242, 240, 237]));
    let hdr_bg = Rgb([53, 47, 45]);
    let white = Rgb([255, 255, 255]);
    let border = Rgb([172, 161, 152]);
    let tiles = [
        (
            "TARGET DESIGN",
            image::imageops::resize(ref_rgb, cell_w, cell_h, FilterType::Lanczos3),
        ),
        (
            "YOUR PURE-RUST RENDER",
            image::imageops::resize(ren_rgb, cell_w, cell_h, FilterType::Lanczos3),
        ),
    ];
    for (c, (label, tile)) in tiles.iter().enumerate() {
        let x0 = pad + (c as u32) * (cell_w + pad);
        for y in 6..(hdr_h - 4) {
            for x in x0..(x0 + cell_w).min(total_w) {
                canvas.put_pixel(x, y, hdr_bg);
            }
        }
        draw_bitmap_text(&mut canvas, label, x0 + 8, 12, 2, white);
        image::imageops::overlay(&mut canvas, tile, i64::from(x0), i64::from(hdr_h));
        for bx in x0..(x0 + cell_w) {
            canvas.put_pixel(bx, hdr_h, border);
            canvas.put_pixel(bx, hdr_h + cell_h - 1, border);
        }
        for by in hdr_h..(hdr_h + cell_h) {
            canvas.put_pixel(x0, by, border);
            canvas.put_pixel(x0 + cell_w - 1, by, border);
        }
    }
    encode_jpeg(&canvas, 84)
}

fn resize_rgb_to_width(img: &RgbImage, target_w: u32) -> RgbImage {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || w == target_w {
        return img.clone();
    }
    let target_h = ((u64::from(h) * u64::from(target_w)) / u64::from(w)).max(1) as u32;
    image::imageops::resize(img, target_w, target_h, FilterType::Lanczos3)
}

fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgb8,
    )
    .context("encode JPEG")?;
    Ok(buf)
}

fn bitmap_glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0E],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        _ => [0x00; 7],
    }
}

fn draw_bitmap_text(img: &mut RgbImage, text: &str, x0: u32, y0: u32, scale: u32, color: Rgb<u8>) {
    let (w, h) = img.dimensions();
    let mut cx = x0;
    for ch in text.chars() {
        let rows = bitmap_glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            let py = y0 + (ry as u32) * scale + sy;
                            if px < w && py < h {
                                img.put_pixel(px, py, color);
                            }
                        }
                    }
                }
            }
        }
        cx = cx.saturating_add(6 * scale);
    }
}

/// `pptx_tool` action `"ruler_preview"`: render a compact JPEG target reference with
/// a 100pt coordinate grid overlay in pure Rust.
pub fn ruler_preview(ctx: &Context, r: &Value) -> Result<Value> {
    let input_path = ctx.path(string(r, "input")?)?;
    let out_path = ctx.path(string(r, "output")?)?;
    let width = r
        .get("width")
        .and_then(Value::as_u64)
        .map(|v| (v as u32).clamp(320, 2400))
        .unwrap_or(1200);
    let slide_size_pt = r
        .get("slide_size_pt")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .and_then(|a| Some([a[0].as_f64()?, a[1].as_f64()?]))
        .unwrap_or([960.0, 540.0]);
    let step_pt = r.get("step_pt").and_then(Value::as_u64).unwrap_or(100) as u32;

    let rgb = image::load_from_memory(&ctx.read(&input_path)?)
        .context("decode input image for ruler_preview")?
        .to_rgb8();
    let mut canvas = resize_rgb_to_width(&rgb, width);
    let (cw, ch) = canvas.dimensions();
    let grid_col = Rgb([206, 195, 184]);
    let lbl_col = Rgb([160, 60, 40]);

    let mut xpt = 0u32;
    while f64::from(xpt) <= slide_size_pt[0] + 0.5 {
        let px = ((f64::from(xpt) / slide_size_pt[0]) * f64::from(cw)).round() as u32;
        if px < cw {
            for y in 0..ch {
                canvas.put_pixel(px, y, grid_col);
            }
            if xpt > 0 {
                draw_bitmap_text(&mut canvas, &xpt.to_string(), px + 3, 4, 2, lbl_col);
            }
        }
        xpt += step_pt;
    }
    let mut ypt = 0u32;
    while f64::from(ypt) <= slide_size_pt[1] + 0.5 {
        let py = ((f64::from(ypt) / slide_size_pt[1]) * f64::from(ch)).round() as u32;
        if py < ch {
            for x in 0..cw {
                canvas.put_pixel(x, py, grid_col);
            }
            if ypt > 0 {
                draw_bitmap_text(&mut canvas, &ypt.to_string(), 4, py + 3, 2, lbl_col);
            }
        }
        ypt += step_pt;
    }

    let bytes = encode_jpeg(&canvas, 84)?;
    ctx.replace_bytes(&out_path, &bytes)?;
    Ok(json!({
        "status": "ok",
        "output": ctx.binding(&out_path)?,
        "width": cw,
        "height": ch
    }))
}

/// `pptx_tool` action `"contact_sheet"`: compose a multi-row side-by-side comparison JPEG
/// entirely in pure Rust (zero Python PIL).
pub fn contact_sheet(ctx: &Context, r: &Value) -> Result<Value> {
    let out_path = ctx.path(string(r, "output")?)?;
    let rows = r
        .get("rows")
        .and_then(Value::as_array)
        .context("contact_sheet requires rows array")?;
    ensure!(!rows.is_empty(), "contact_sheet rows cannot be empty");

    let titles: Vec<String> = r
        .get("titles")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let cols = rows
        .iter()
        .filter_map(|row| row.get("images").and_then(Value::as_array).map(Vec::len))
        .max()
        .unwrap_or(1)
        .max(titles.len());
    let cell_w = r
        .get("cell_width")
        .and_then(Value::as_u64)
        .map(|v| (v as u32).clamp(240, 1280))
        .unwrap_or(640);
    let cell_h = ((u64::from(cell_w) * 9) / 16).max(1) as u32;
    let pad = 16u32;
    let hdr_h = if titles.is_empty() { 0 } else { 42 };
    let row_lbl_h = 26u32;
    let total_w = pad + (cols as u32) * (cell_w + pad);
    let total_h = hdr_h + (rows.len() as u32) * (row_lbl_h + cell_h + pad) + pad;

    let mut canvas = RgbImage::from_pixel(total_w, total_h, Rgb([242, 240, 237]));
    let hdr_bg = Rgb([53, 47, 45]);
    let white = Rgb([255, 255, 255]);
    let ink = Rgb([53, 47, 45]);
    let border = Rgb([172, 161, 152]);

    for (c, title) in titles.iter().enumerate() {
        let x0 = pad + (c as u32) * (cell_w + pad);
        for y in 8..(hdr_h - 4) {
            for x in x0..(x0 + cell_w).min(total_w) {
                canvas.put_pixel(x, y, hdr_bg);
            }
        }
        draw_bitmap_text(&mut canvas, title, x0 + 10, 16, 2, white);
    }

    let mut y = hdr_h;
    for row in rows {
        let label = row.get("label").and_then(Value::as_str).unwrap_or("");
        if !label.is_empty() {
            draw_bitmap_text(&mut canvas, label, pad, y + 6, 2, ink);
        }
        y += row_lbl_h;
        if let Some(imgs) = row.get("images").and_then(Value::as_array) {
            for (c, img_val) in imgs.iter().enumerate() {
                let Some(rel) = img_val.as_str() else {
                    continue;
                };
                let p = ctx.path(rel)?;
                let rgb = image::load_from_memory(&ctx.read(&p)?)
                    .with_context(|| format!("decode contact_sheet image {rel}"))?
                    .to_rgb8();
                let tile = image::imageops::resize(&rgb, cell_w, cell_h, FilterType::Lanczos3);
                let x0 = pad + (c as u32) * (cell_w + pad);
                image::imageops::overlay(&mut canvas, &tile, i64::from(x0), i64::from(y));
                for bx in x0..(x0 + cell_w) {
                    canvas.put_pixel(bx, y, border);
                    canvas.put_pixel(bx, y + cell_h - 1, border);
                }
                for by in y..(y + cell_h) {
                    canvas.put_pixel(x0, by, border);
                    canvas.put_pixel(x0 + cell_w - 1, by, border);
                }
            }
        }
        y += cell_h + pad;
    }

    let quality = r.get("quality").and_then(Value::as_u64).unwrap_or(86) as u8;
    let bytes = encode_jpeg(&canvas, quality)?;
    ctx.replace_bytes(&out_path, &bytes)?;
    Ok(json!({
        "status": "ok",
        "output": ctx.binding(&out_path)?,
        "width": total_w,
        "height": total_h,
        "rows": rows.len(),
        "cols": cols
    }))
}

/// `pptx_tool` action `"verify_restyle"`: verify verbatim text-box & speaker-notes
/// preservation between `source` and `output` `.pptx` files in pure Rust.
pub fn verify_restyle(ctx: &Context, r: &Value) -> Result<Value> {
    let src_path = ctx.path(string(r, "source")?)?;
    let out_path = ctx.path(string(r, "output")?)?;
    let src_doc = open(ctx, &src_path)?;
    let out_doc = open(ctx, &out_path)?;
    ensure!(
        src_doc.slides.len() == out_doc.slides.len(),
        "slide count mismatch: source {} vs output {}",
        src_doc.slides.len(),
        out_doc.slides.len()
    );

    let mut per_slide = Vec::with_capacity(src_doc.slides.len());
    let mut total_texts = 0usize;
    let mut matched_slides = 0usize;
    let mut matched_notes = 0usize;

    for (idx, (s_src, s_out)) in src_doc.slides.iter().zip(out_doc.slides.iter()).enumerate() {
        let mut t_src: Vec<String> = s_src
            .shapes
            .iter()
            .filter_map(|sh| sh.text.as_ref().map(|tb| tb.text()))
            .filter(|s| !s.trim().is_empty())
            .collect();
        let mut t_out: Vec<String> = s_out
            .shapes
            .iter()
            .filter_map(|sh| sh.text.as_ref().map(|tb| tb.text()))
            .filter(|s| !s.trim().is_empty())
            .collect();
        t_src.sort();
        t_out.sort();
        let text_ok = t_src == t_out;
        let notes_ok = s_src.notes.text() == s_out.notes.text();
        total_texts += t_src.len();
        if text_ok {
            matched_slides += 1;
        }
        if notes_ok {
            matched_notes += 1;
        }
        per_slide.push(json!({
            "slide_index": idx + 1,
            "source_text_boxes": t_src.len(),
            "output_text_boxes": t_out.len(),
            "text_exact_match": text_ok,
            "notes_exact_match": notes_ok,
            "notes_chars": s_out.notes.text().chars().count()
        }));
    }

    Ok(json!({
        "status": if matched_slides == src_doc.slides.len() && matched_notes == src_doc.slides.len() {
            "verified"
        } else {
            "mismatch"
        },
        "slide_count": src_doc.slides.len(),
        "total_text_boxes": total_texts,
        "matched_text_slides": matched_slides,
        "matched_notes_slides": matched_notes,
        "slides": per_slide
    }))
}

/// `pptx_tool` action `"combine_restyle"`: merge multiple single-slide JSON specs into
/// one unified `restyle.json` and execute `restyle()` in pure Rust.
pub fn combine_restyle(ctx: &Context, r: &Value) -> Result<Value> {
    let spec_paths = r
        .get("specs")
        .and_then(Value::as_array)
        .context("combine_restyle requires specs array of slide JSON paths")?;
    ensure!(!spec_paths.is_empty(), "specs array cannot be empty");

    let mut slides = Vec::with_capacity(spec_paths.len());
    for v in spec_paths {
        let rel = v.as_str().context("specs entries must be path strings")?;
        let p = ctx.path(rel)?;
        let raw = ctx.read(&p)?;
        let slide: RestyleSlideSpec =
            serde_json::from_slice(&raw).with_context(|| format!("parse slide spec {rel}"))?;
        slides.push(slide);
    }
    slides.sort_by_key(|s| s.slide_index);

    let combined = RestyleSpec {
        units: "pt".to_string(),
        canvas_px: None,
        strict_text_preservation: true,
        slides,
    };
    let spec_out_rel = r
        .get("spec_out")
        .and_then(Value::as_str)
        .unwrap_or("restyle.json");
    ctx.replace_json(ctx.path(spec_out_rel)?, &serde_json::to_value(&combined)?)?;

    let mut req = r.clone();
    if let Value::Object(map) = &mut req {
        map.insert("action".into(), json!("restyle"));
        map.insert("spec".into(), json!(spec_out_rel));
    }
    restyle(ctx, &req)
}

/// `pptx_tool` action `"restyle_sdk"`: emit the canonical zero-dependency Rust SDK
/// source file (`restyle_sdk.rs`) into the workspace.
pub fn restyle_sdk(ctx: &Context, r: &Value) -> Result<Value> {
    let out_rel = r
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or("restyle_sdk.rs");
    let out_path = ctx.path(out_rel)?;
    ctx.replace_bytes(&out_path, RESTYLE_SDK_TEMPLATE.as_bytes())?;
    Ok(json!({
        "status": "ok",
        "output": ctx.binding(&out_path)?
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_ctx(tag: &str) -> (PathBuf, Context) {
        let dir =
            std::env::temp_dir().join(format!("octos-restyle-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = Context::new(&dir).unwrap();
        (dir, ctx)
    }

    #[test]
    fn detect_blank_clusters_locates_dark_icon_blocks() {
        let mut img = RgbImage::from_pixel(960, 540, Rgb([245, 242, 238]));
        // Draw two 80x60 dark icons at (100, 120) and (500, 300)
        for y in 120..180 {
            for x in 100..180 {
                img.put_pixel(x, y, Rgb([60, 50, 45]));
            }
        }
        for y in 300..360 {
            for x in 500..580 {
                img.put_pixel(x, y, Rgb([60, 50, 45]));
            }
        }
        let boxes = detect_blank_clusters(&img, [960.0, 540.0], 8);
        assert_eq!(boxes.len(), 2);
        assert!((boxes[0][0] - 100.0).abs() <= 12.0);
        assert!((boxes[0][1] - 120.0).abs() <= 12.0);
        assert!((boxes[1][0] - 500.0).abs() <= 12.0);
        assert!((boxes[1][1] - 300.0).abs() <= 12.0);
    }

    #[test]
    fn ruler_preview_contact_sheet_and_sdk_template_work_without_python() {
        let (dir, ctx) = temp_ctx("tools");
        let img = RgbImage::from_pixel(640, 360, Rgb([245, 242, 238]));
        img.save(dir.join("in.png")).unwrap();

        let rp = ruler_preview(
            &ctx,
            &json!({ "input": "in.png", "output": "ruler.jpg", "width": 640 }),
        )
        .unwrap();
        assert_eq!(rp["status"], "ok");
        assert!(dir.join("ruler.jpg").exists());

        let cs = contact_sheet(
            &ctx,
            &json!({
                "output": "sheet.jpg",
                "titles": ["COL A", "COL B"],
                "cell_width": 320,
                "rows": [{ "label": "S01", "images": ["in.png", "ruler.jpg"] }]
            }),
        )
        .unwrap();
        assert_eq!(cs["status"], "ok");
        assert!(dir.join("sheet.jpg").exists());

        let sdk = restyle_sdk(&ctx, &json!({ "output": "restyle_sdk.rs" })).unwrap();
        assert_eq!(sdk["status"], "ok");
        assert!(dir.join("restyle_sdk.rs").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_helpers_catch_text_overflow_cramped_wrap_and_stroke_hits() {
        let tp = RestyleTextPlacement {
            shape_index: 7,
            bounds: [10.0, 10.0, 28.0, 20.0],
            size_pt: Some(12.0),
            para_sizes_pt: vec![],
            color: None,
            para_colors: vec![],
            emphasis_color: None,
            bold: None,
            para_bolds: vec![],
            italic: None,
            font: None,
            latin_font: None,
            align: None,
            anchor: None,
            wrap: Some(true),
            rotation: None,
            line_spacing: None,
        };
        let cramped = estimate_text_fit(
            &["全栈开放智能体治理".to_string()],
            &tp,
            tp.bounds,
            12.0,
            0.0,
        )
        .expect("should flag cramped vertical wrap");
        assert_eq!(cramped["kind"], "cramped_wrap");

        // Segment passing cleanly through the middle of a [100,100,80,30] box
        let clip = segment_rect_clip_len([80.0, 115.0], [200.0, 115.0], [100.0, 100.0, 80.0, 30.0]);
        assert!((clip - 80.0).abs() < 0.01);

        // Side-by-side compare JPEG & quadrant diff
        let a = RgbImage::from_pixel(320, 180, Rgb([245, 242, 238]));
        let mut b = a.clone();
        for y in 0..90 {
            for x in 0..160 {
                b.put_pixel(x, y, Rgb([40, 40, 40]));
            }
        }
        let diff = compute_quadrant_diff(&a, &b);
        assert!(diff["quadrants_pct"]["tl"].as_f64().unwrap() > 95.0);
        assert_eq!(diff["quadrants_pct"]["br"].as_f64().unwrap(), 0.0);
        let jpg = render_side_by_side_compare(&a, &b, 320).unwrap();
        assert!(jpg.len() > 1000);
    }

    #[test]
    fn large_opaque_panel_covering_small_blank_icon_cluster_is_detected() {
        let mut img = RgbImage::from_pixel(960, 540, Rgb([245, 242, 238]));
        // Draw one 60x50 dark icon inside the left half of the slide.
        for y in 380..430 {
            for x in 60..120 {
                img.put_pixel(x, y, Rgb([55, 48, 44]));
            }
        }
        let paper = estimate_corner_paper_rgb(&img);
        let clusters = detect_blank_clusters(&img, [960.0, 540.0], 8);
        assert_eq!(clusters.len(), 1);
        // Large half-slide opaque panel [12, 78, 448, 422]: dark pixel fraction is < 2%,
        // yet it covers 100% of the icon cluster!
        let panel = [12.0, 78.0, 448.0, 422.0];
        let (dark_px, frac) = dark_ink_stats(&img, paper, panel, 960.0, 540.0);
        assert!(dark_px >= 120);
        assert!(frac < 0.035);
        let covered = clusters.iter().any(|c| {
            let ix = ((panel[0] + panel[2]).min(c[0] + c[2]) - panel[0].max(c[0])).max(0.0);
            let iy = ((panel[1] + panel[3]).min(c[1] + c[3]) - panel[1].max(c[1])).max(0.0);
            (ix * iy) / (c[2] * c[3]).max(1.0) >= 0.30
        });
        assert!(
            covered,
            "large opaque panel must be flagged for covering icon cluster"
        );
    }
}
