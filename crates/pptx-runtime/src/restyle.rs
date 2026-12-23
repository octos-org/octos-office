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
    deck::{add_native_shape, alloc, blank, open, render_to, render_to_pages},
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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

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

    let mut slides_out = Vec::with_capacity(doc.slides.len());
    let mut total_text_shapes = 0usize;
    let mut notes_slides = 0usize;

    for (s_idx, slide) in doc.slides.iter().enumerate() {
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

    let renders = if let Some(rdir) = r.get("render_dir").and_then(Value::as_str) {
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
        Some(render_to_pages(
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
