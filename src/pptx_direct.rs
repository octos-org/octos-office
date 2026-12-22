//! Codex-style direct programmable DeckCraft workflow (`mode = "direct"`).
//!
//! Replaces brittle pixel-threshold shape-guessing heuristics and 3-role
//! Maker/Reviewer/Arbitrator bureaucracy with a lean single-owner self-refining
//! loop per slide (run in parallel across all slides via `workflow_run`):
//!
//! 1. **Factual prep only (pure Rust, ~2s):** measure canvas size & border
//!    color, run OCR (with exact rotated `quad` angles & font heights), and
//!    render a pixel-coordinate ruler overlay (`ref-ruler.jpg`) so the model
//!    reads exact `[x, y, w, h]` coordinates straight off any slide design.
//! 2. **Turn 1 (`build`):** model emits a flat, expressive slide spec using full
//!    DeckCraft vector primitives (rich multi-color inline `runs`, `rotation`,
//!    `italic`, custom Bézier `path` / `a:custGeom`, transparent fills, dashes,
//!    arrowheads, `z`-order, and auto-inpainted transparent `artwork` crops).
//! 3. **Turn 2–3 (`polish`):** pure Rust builds & renders the real PPTX via
//!    DeckCraft + runs deterministic QA (OCR recall, font fallbacks, overlaps,
//!    off-canvas, text-bar collisions, anti-cheat bounds); the SAME page owner
//!    inspects `[ref-ruler | render | blank]` and either returns `{"done":true}`
//!    or emits one compact delta patch.
//! 4. **Finalize (pure Rust, ~1s):** merges all page specs into one multi-slide
//!    DeckCraft presentation and writes the final `.pptx` + preview PNGs.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use eyre::{Context as _, Result, bail, eyre};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{GenericImageView, Rgb, RgbImage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::pptx_bridge;

const PREVIEW_WIDTH: u32 = 1376;
const RULER_MARGIN_LEFT: u32 = 54;
const RULER_MARGIN_TOP: u32 = 30;
const JPEG_QUALITY: u8 = 86;
const MAX_TURNS: u32 = 3;
const MAX_ATTEMPTS: u32 = 5;
const MAX_INLINE_INPUT_BYTES: usize = 48 * 1024;
const MAX_ERROR_CHARS: usize = 2000;
const MAX_NEXT_JOBS_BYTES: usize = 180_000;
const MAX_REPEAT_INSTANCES: usize = 256;

const DIRECT_SYSTEM_PROMPT: &str = "\
You are an expert presentation engineer building pixel-faithful, genuinely editable 16:9 PowerPoint slides directly on the pure-Rust DeckCraft engine.\n\
Keep internal reasoning brief and decisive (under 150 words — round coordinates to the nearest 5px, NEVER re-verify every coordinate pixel-by-pixel or loop on self-checks; on polish turns spend at most 3 short bullets and immediately reply {\"done\":true} if visually aligned and hard_issues is empty) and output ONLY one valid JSON object with no markdown fences.\n\
You have full vector expressiveness: inline multi-color text `runs`, rotated/slanted labels, custom Bézier `path` (`M/L/C/Q/Z`), dashes, arrowheads, transparent fills (`color:\"none\"`), `z`-order, compact `repeat` arrays for dot/rating matrices or grids, and auto-inpainted transparent `artwork` crops.\n\
Token-budget rule: NEVER emit >30 repetitive micro-shapes (dot matrices, rating circles, dense tick grids) individually — represent each row/grid with ONE shape using `repeat` (or a clean `artwork` crop).\n\
Be faithful to every word, number, color, slant, divider, connector, card, and illustration in the reference slide.";

/// 5x7 crisp bitmap glyphs for digits `0..=9` used to draw the coordinate ruler.
const DIGITS_5X7: [[u8; 7]; 10] = [
    [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E], // 0
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E], // 1
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F], // 2
    [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E], // 3
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02], // 4
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E], // 5
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E], // 6
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08], // 7
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E], // 8
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C], // 9
];

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DirectPagePrep {
    pub page_id: String,
    pub ref_path: String,
    pub ref_sha256: String,
    pub bg_path: String,
    pub bg_sha256: String,
    pub is_raw_image: bool,
    #[serde(default)]
    pub canvas_color: Option<String>,
    pub canvas: CanvasSpec,
    pub ref_ruler: String,
    #[serde(default)]
    pub bg_preview: Option<String>,
    pub ocr_lines: Vec<MeasuredLine>,
    #[serde(default)]
    pub inputs_excerpt: Value,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CanvasSpec {
    pub width_px: f64,
    pub height_px: f64,
    pub width_in: f64,
    pub height_in: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MeasuredLine {
    pub text: String,
    pub box_px: [f64; 4],
    pub color: String,
    pub approx_pt: f64,
    #[serde(default)]
    pub rotation: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quad: Option<[[f64; 2]; 4]>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct DirectPageState {
    pub turn: u32,
    pub attempts: u32,
    pub done: bool,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Last compact author-level slide JSON (`texts`, `shapes`, `artwork`).
    #[serde(default)]
    pub last_author_path: Option<String>,
    /// Last normalized `octos-pptx` spec JSON ready for DeckCraft `build`.
    #[serde(default)]
    pub last_spec_path: Option<String>,
    #[serde(default)]
    pub last_render_jpg: Option<String>,
    #[serde(default)]
    pub last_blank_jpg: Option<String>,
    #[serde(default)]
    pub last_qa: Option<Value>,
    #[serde(default)]
    pub consumed_outputs: Vec<String>,
}

pub struct DirectPrepareSpec<'a> {
    pub id: &'a str,
    pub reference: &'a str,
    pub ref_sha256: &'a str,
    pub background: Option<(&'a str, &'a str)>,
    pub inputs: &'a [String],
}

fn page_dir_rel(short_id: &str, page_id: &str) -> String {
    format!(".octos/direct/{short_id}/{page_id}")
}

fn prep_path(workspace: &Path, short_id: &str, page_id: &str) -> std::path::PathBuf {
    workspace
        .join(page_dir_rel(short_id, page_id))
        .join("prep.json")
}

fn state_path(workspace: &Path, short_id: &str, page_id: &str) -> std::path::PathBuf {
    workspace
        .join(page_dir_rel(short_id, page_id))
        .join("state.json")
}

fn load_prep(workspace: &Path, short_id: &str, page_id: &str) -> Result<DirectPagePrep> {
    let p = prep_path(workspace, short_id, page_id);
    let raw = fs::read(&p).wrap_err_with(|| format!("read direct prep {}", p.display()))?;
    serde_json::from_slice(&raw).wrap_err("parse direct prep.json")
}

fn load_state(workspace: &Path, short_id: &str, page_id: &str) -> DirectPageState {
    let p = state_path(workspace, short_id, page_id);
    fs::read(&p)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_state(
    workspace: &Path,
    short_id: &str,
    page_id: &str,
    state: &DirectPageState,
) -> Result<()> {
    let p = state_path(workspace, short_id, page_id);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&p, serde_json::to_vec_pretty(state)?)?;
    Ok(())
}

/// Prepare all pages in parallel: pure factual measurement ONLY (canvas color,
/// rotated-quad OCR, coordinate ruler image). Zero heuristic shape guessing.
pub fn prepare_pages(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    pages: &[DirectPrepareSpec<'_>],
) -> Result<()> {
    let results: Vec<Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = pages
            .iter()
            .map(|spec| {
                scope.spawn(move || prepare_one_page(workspace, short_id, coordinator, spec))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| eyre!("direct page prep thread panicked"))?
            })
            .collect()
    });
    for r in results {
        r?;
    }
    Ok(())
}

fn prepare_one_page(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    spec: &DirectPrepareSpec<'_>,
) -> Result<()> {
    let dir_rel = page_dir_rel(short_id, spec.id);
    fs::create_dir_all(workspace.join(&dir_rel))?;

    let ref_img = image::open(workspace.join(spec.reference))
        .wrap_err_with(|| format!("open reference `{}`", spec.reference))?;
    let (w_px, h_px) = ref_img.dimensions();
    let width_in = 13.3333_f64;
    let height_in = width_in * (f64::from(h_px) / f64::from(w_px.max(1)));
    let canvas = CanvasSpec {
        width_px: f64::from(w_px),
        height_px: f64::from(h_px),
        width_in,
        height_in,
    };

    let ref_rgb = ref_img.to_rgb8();
    let ref_ruler_rel = format!("{dir_rel}/ref-ruler.jpg");
    save_ruler_overlay_jpeg(
        &ref_rgb,
        &workspace.join(&ref_ruler_rel),
        PREVIEW_WIDTH,
        w_px,
        h_px,
    )?;

    let (bg_path, bg_sha256, bg_preview, is_raw_image, canvas_color) = match spec.background {
        Some((bp, bsha)) => {
            let bg_img = image::open(workspace.join(bp))
                .wrap_err_with(|| format!("open background `{bp}`"))?;
            let bg_prev_rel = format!("{dir_rel}/bg-1376.jpg");
            save_jpeg_preview(&bg_img, &workspace.join(&bg_prev_rel), PREVIEW_WIDTH)?;
            (
                bp.to_string(),
                bsha.to_string(),
                Some(bg_prev_rel),
                false,
                None,
            )
        }
        None => {
            let clean_rel = format!("{dir_rel}/clean-canvas.png");
            let (clean_sha, hex) =
                generate_clean_canvas_png(&ref_rgb, &workspace.join(&clean_rel))?;
            (clean_rel, clean_sha, None, true, Some(hex))
        }
    };

    let ocr_rel = format!("{dir_rel}/ocr.json");
    let ocr_lines = run_ocr_and_sample(
        workspace,
        coordinator,
        spec.reference,
        &ocr_rel,
        &ref_rgb,
        &canvas,
    );
    let inputs_excerpt = extract_page_inputs(workspace, spec.id, spec.inputs);

    let prep = DirectPagePrep {
        page_id: spec.id.to_string(),
        ref_path: spec.reference.to_string(),
        ref_sha256: spec.ref_sha256.to_string(),
        bg_path,
        bg_sha256,
        is_raw_image,
        canvas_color,
        canvas,
        ref_ruler: ref_ruler_rel,
        bg_preview,
        ocr_lines,
        inputs_excerpt,
    };
    fs::write(
        prep_path(workspace, short_id, spec.id),
        serde_json::to_vec_pretty(&prep)?,
    )?;
    save_state(workspace, short_id, spec.id, &DirectPageState::default())?;
    Ok(())
}

/// Render a crisp coordinate-ruler version of a slide (reference OR render):
/// - Left (`RULER_MARGIN_LEFT`) & top (`RULER_MARGIN_TOP`) white ruler strips
///   labeled every 200 canvas px using bold 2× bitmap digits (with 100px minor
///   ticks & faint sub-gridlines) mapped to `(canvas_w_px, canvas_h_px)`.
/// - Identical canvas-pixel ticks on BOTH `ref-ruler.jpg` and `render-a*.jpg`
///   let the model read exact pixel coordinates and deltas directly off images.
pub(crate) fn save_ruler_overlay_jpeg(
    src: &RgbImage,
    dest: &Path,
    target_slide_w: u32,
    canvas_w_px: u32,
    canvas_h_px: u32,
) -> Result<()> {
    let (sw, sh) = src.dimensions();
    let rw = target_slide_w.min(sw).max(1);
    let rh = ((u64::from(sh) * u64::from(rw)) / u64::from(sw.max(1))).max(1) as u32;
    let resized = if rw == sw && rh == sh {
        src.clone()
    } else {
        image::imageops::resize(src, rw, rh, FilterType::Lanczos3)
    };

    let cw = canvas_w_px.max(1);
    let ch = canvas_h_px.max(1);
    let out_w = rw + RULER_MARGIN_LEFT;
    let out_h = rh + RULER_MARGIN_TOP;
    let mut canvas = RgbImage::from_pixel(out_w, out_h, Rgb([248, 250, 253]));

    // Copy resized slide into `[RULER_MARGIN_LEFT.., RULER_MARGIN_TOP..]`.
    for y in 0..rh {
        for x in 0..rw {
            canvas.put_pixel(
                x + RULER_MARGIN_LEFT,
                y + RULER_MARGIN_TOP,
                *resized.get_pixel(x, y),
            );
        }
    }

    // Ruler separator lines.
    for x in 0..out_w {
        canvas.put_pixel(x, RULER_MARGIN_TOP - 1, Rgb([110, 125, 145]));
    }
    for y in 0..out_h {
        canvas.put_pixel(RULER_MARGIN_LEFT - 1, y, Rgb([110, 125, 145]));
    }

    let major_step = if cw >= 1600 { 200u32 } else { 100u32 };
    let minor_step = major_step / 2;
    let blend = |p: Rgb<u8>, g: [u8; 3], a: f32| -> Rgb<u8> {
        let inv = 1.0 - a;
        Rgb([
            (f32::from(p.0[0]) * inv + f32::from(g[0]) * a).round() as u8,
            (f32::from(p.0[1]) * inv + f32::from(g[1]) * a).round() as u8,
            (f32::from(p.0[2]) * inv + f32::from(g[2]) * a).round() as u8,
        ])
    };

    // Vertical gridlines & bold 2× X labels.
    let mut cx = 0u32;
    while cx <= cw {
        let is_major = cx.is_multiple_of(major_step);
        let gx = RULER_MARGIN_LEFT
            + ((u64::from(cx) * u64::from(rw)) / u64::from(cw)).min(u64::from(rw - 1)) as u32;
        let tick_h = if is_major { 8u32 } else { 4u32 };
        for ty in (RULER_MARGIN_TOP - tick_h)..RULER_MARGIN_TOP {
            canvas.put_pixel(gx, ty, Rgb([30, 50, 80]));
        }
        if cx > 0 && cx < cw {
            let alpha = if is_major { 0.16 } else { 0.07 };
            for y in RULER_MARGIN_TOP..out_h {
                let p = *canvas.get_pixel(gx, y);
                canvas.put_pixel(gx, y, blend(p, [25, 115, 210], alpha));
            }
        }
        if is_major {
            let label = cx.to_string();
            let text_w = (label.len() as u32) * 12;
            let lx = gx.saturating_sub(text_w / 2).max(RULER_MARGIN_LEFT + 1);
            if lx + text_w < out_w {
                draw_bitmap_number_scaled(&mut canvas, lx, 5, &label, Rgb([20, 35, 65]), 2);
            }
        }
        cx += minor_step;
    }

    // Horizontal gridlines & bold 2× Y labels.
    let mut cy = 0u32;
    while cy <= ch {
        let is_major = cy.is_multiple_of(major_step);
        let gy = RULER_MARGIN_TOP
            + ((u64::from(cy) * u64::from(rh)) / u64::from(ch)).min(u64::from(rh - 1)) as u32;
        let tick_w = if is_major { 7u32 } else { 4u32 };
        for tx in (RULER_MARGIN_LEFT - tick_w)..RULER_MARGIN_LEFT {
            canvas.put_pixel(tx, gy, Rgb([30, 50, 80]));
        }
        if cy > 0 && cy < ch {
            let alpha = if is_major { 0.16 } else { 0.07 };
            for x in RULER_MARGIN_LEFT..out_w {
                let p = *canvas.get_pixel(x, gy);
                canvas.put_pixel(x, gy, blend(p, [25, 115, 210], alpha));
            }
        }
        if is_major {
            let label = cy.to_string();
            let text_w = (label.len() as u32) * 11;
            let lx = (RULER_MARGIN_LEFT.saturating_sub(tick_w + 2)).saturating_sub(text_w);
            let ly = gy.saturating_sub(7).max(RULER_MARGIN_TOP + 1);
            if ly + 14 < out_h {
                draw_bitmap_number_scaled(&mut canvas, lx, ly, &label, Rgb([20, 35, 65]), 2);
            }
        }
        cy += minor_step;
    }

    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    enc.encode(
        canvas.as_raw(),
        canvas.width(),
        canvas.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    fs::write(dest, out)?;
    Ok(())
}

fn draw_bitmap_number_scaled(
    img: &mut RgbImage,
    x0: u32,
    y0: u32,
    text: &str,
    col: Rgb<u8>,
    scale: u32,
) {
    let (w, h) = img.dimensions();
    let s = scale.max(1);
    let mut cx = x0;
    for b in text.bytes() {
        if b.is_ascii_digit() {
            let glyph = &DIGITS_5X7[(b - b'0') as usize];
            for (row, &bits) in glyph.iter().enumerate() {
                for col_i in 0..5u32 {
                    if (bits & (1 << (4 - col_i))) != 0 {
                        for dy in 0..s {
                            let py = y0 + (row as u32) * s + dy;
                            if py >= h {
                                continue;
                            }
                            for dx in 0..s {
                                let px = cx + col_i * s + dx;
                                if px < w {
                                    img.put_pixel(px, py, col);
                                }
                            }
                        }
                    }
                }
            }
        }
        cx += 5 * s + 1;
    }
}

pub(crate) fn save_jpeg_preview(
    img: &image::DynamicImage,
    dest: &Path,
    max_width: u32,
) -> Result<()> {
    let (w, h) = img.dimensions();
    let resized = if w > max_width {
        let new_h = ((u64::from(h) * u64::from(max_width)) / u64::from(w)).max(1) as u32;
        img.resize_exact(max_width, new_h, FilterType::Lanczos3)
    } else {
        img.clone()
    };
    let rgb = resized.to_rgb8();
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    fs::write(dest, out)?;
    Ok(())
}

fn generate_clean_canvas_png(rgb: &RgbImage, dest: &Path) -> Result<(String, String)> {
    let (w, h) = rgb.dimensions();
    let margin = 16.min(w / 8).min(h / 8).max(1);
    let step_x = (w / 64).max(1);
    let step_y = (h / 36).max(1);
    let mut rs = Vec::new();
    let mut gs = Vec::new();
    let mut bs = Vec::new();
    for y in (0..margin).chain(h.saturating_sub(margin)..h) {
        let mut x = 0;
        while x < w {
            let p = rgb.get_pixel(x, y).0;
            rs.push(p[0]);
            gs.push(p[1]);
            bs.push(p[2]);
            x += step_x;
        }
    }
    for x in (0..margin).chain(w.saturating_sub(margin)..w) {
        let mut y = margin;
        while y < h.saturating_sub(margin) {
            let p = rgb.get_pixel(x, y).0;
            rs.push(p[0]);
            gs.push(p[1]);
            bs.push(p[2]);
            y += step_y;
        }
    }
    let median = |v: &mut Vec<u8>| -> u8 {
        if v.is_empty() {
            return 248;
        }
        v.sort_unstable();
        v[v.len() / 2]
    };
    let bg = [median(&mut rs), median(&mut gs), median(&mut bs)];
    let hex = format!("{:02X}{:02X}{:02X}", bg[0], bg[1], bg[2]);
    let canvas = RgbImage::from_pixel(w, h, Rgb(bg));
    let mut buf = std::io::Cursor::new(Vec::new());
    canvas.write_to(&mut buf, image::ImageFormat::Png)?;
    let bytes = buf.into_inner();
    let sha = format!("{:x}", Sha256::digest(&bytes));
    fs::write(dest, &bytes)?;
    Ok((sha, hex))
}

fn run_ocr_and_sample(
    workspace: &Path,
    coordinator: &str,
    ref_rel: &str,
    ocr_rel: &str,
    ref_rgb: &RgbImage,
    canvas: &CanvasSpec,
) -> Vec<MeasuredLine> {
    let Ok(val) = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "ocr", "input": ref_rel, "output": ocr_rel }),
        Some(coordinator),
    ) else {
        return Vec::new();
    };
    if val["tool_success"] == false {
        return Vec::new();
    }
    let pt_per_px = (canvas.height_in * 72.0) / canvas.height_px;
    let Some(dets) = val["detections"].as_array() else {
        return Vec::new();
    };
    let mut lines = Vec::with_capacity(dets.len());
    for det in dets {
        let Some(text) = det["text"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(arr) = det["box"].as_array().filter(|a| a.len() == 4) else {
            continue;
        };
        let (Some(x), Some(y), Some(w), Some(h)) = (
            arr[0].as_f64(),
            arr[1].as_f64(),
            arr[2].as_f64(),
            arr[3].as_f64(),
        ) else {
            continue;
        };
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
            continue;
        }
        let mut quad: Option<[[f64; 2]; 4]> = None;
        let mut rotation = 0.0f64;
        let mut box_px = [x.round(), y.round(), w.round(), h.round()];
        let mut height_for_pt = h;
        if let Some(qarr) = det["quad"].as_array().filter(|q| q.len() == 4) {
            let mut pts = [[0.0f64; 2]; 4];
            let mut ok = true;
            for (i, pt) in qarr.iter().enumerate() {
                if let Some(pa) = pt.as_array().filter(|a| a.len() >= 2)
                    && let (Some(px), Some(py)) = (pa[0].as_f64(), pa[1].as_f64())
                    && px.is_finite()
                    && py.is_finite()
                {
                    pts[i] = [px, py];
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                let dx = pts[1][0] - pts[0][0];
                let dy = pts[1][1] - pts[0][1];
                let angle_deg = dy.atan2(dx).to_degrees();
                if angle_deg.abs() >= 4.0 && angle_deg.abs() <= 86.0 {
                    let rot_w = dx.hypot(dy).max(4.0);
                    let rot_h = (pts[3][0] - pts[0][0])
                        .hypot(pts[3][1] - pts[0][1])
                        .max(4.0);
                    let cx = pts.iter().map(|p| p[0]).sum::<f64>() * 0.25;
                    let cy = pts.iter().map(|p| p[1]).sum::<f64>() * 0.25;
                    rotation = (angle_deg * 2.0).round() / 2.0;
                    box_px = [
                        (cx - rot_w * 0.5).round(),
                        (cy - rot_h * 0.5).round(),
                        rot_w.round(),
                        rot_h.round(),
                    ];
                    height_for_pt = rot_h;
                    quad = Some(pts);
                }
            }
        }
        let color = sample_ink_color(ref_rgb, x, y, w, h);
        let h_pt = height_for_pt * pt_per_px;
        let em_chars = estimate_em_chars(text).max(0.8);
        let w_pt = (box_px[2] / em_chars) * pt_per_px * 0.96;
        let approx_pt =
            ((h_pt * 0.80).min(w_pt.max(h_pt * 0.64)).clamp(6.0, 96.0) * 10.0).round() / 10.0;
        lines.push(MeasuredLine {
            text: text.to_string(),
            box_px,
            color,
            approx_pt,
            rotation,
            quad,
        });
    }
    lines.sort_by(|a, b| {
        let row_a = (a.box_px[1] / 18.0).floor() as i64;
        let row_b = (b.box_px[1] / 18.0).floor() as i64;
        row_a
            .cmp(&row_b)
            .then_with(|| a.box_px[0].total_cmp(&b.box_px[0]))
            .then_with(|| a.box_px[1].total_cmp(&b.box_px[1]))
    });
    merge_adjacent_same_line_ocr(lines, pt_per_px)
}

/// Rejoin rare horizontal mid-line OCR splits (same baseline, same height,
/// same ink color, horizontal gap < 0.45 * line height — e.g. wide titles).
fn merge_adjacent_same_line_ocr(lines: Vec<MeasuredLine>, pt_per_px: f64) -> Vec<MeasuredLine> {
    let mut out: Vec<MeasuredLine> = Vec::with_capacity(lines.len());
    for cur in lines {
        let mut merged = false;
        if let Some(prev) = out.last_mut()
            && prev.rotation.abs() < 4.0
            && cur.rotation.abs() < 4.0
            && prev.quad.is_none()
            && cur.quad.is_none()
        {
            let [px, py, pw, ph] = prev.box_px;
            let [cx, cy, cw, ch] = cur.box_px;
            let min_h = ph.min(ch).max(1.0);
            let max_h = ph.max(ch).max(1.0);
            let gap_x = cx - (px + pw);
            let same_color = match (parse_hex_rgb(&prev.color), parse_hex_rgb(&cur.color)) {
                (Some(a), Some(b)) => {
                    (i32::from(a[0]) - i32::from(b[0])).abs()
                        + (i32::from(a[1]) - i32::from(b[1])).abs()
                        + (i32::from(a[2]) - i32::from(b[2])).abs()
                        <= 36
                }
                _ => false,
            };
            if same_color
                && (py - cy).abs() <= min_h * 0.25
                && (max_h - min_h) <= max_h * 0.22
                && (-10.0..=min_h * 0.45).contains(&gap_x)
            {
                let needs_space = prev
                    .text
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                    && cur
                        .text
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric());
                if needs_space {
                    prev.text.push(' ');
                }
                prev.text.push_str(&cur.text);
                let nx0 = px.min(cx);
                let ny0 = py.min(cy);
                let nx1 = (px + pw).max(cx + cw);
                let ny1 = (py + ph).max(cy + ch);
                let nw = (nx1 - nx0).max(1.0);
                let nh = (ny1 - ny0).max(1.0);
                prev.box_px = [nx0.round(), ny0.round(), nw.round(), nh.round()];
                let h_pt = nh * pt_per_px;
                let em_chars = estimate_em_chars(&prev.text).max(0.8);
                let w_pt = (nw / em_chars) * pt_per_px * 0.96;
                prev.approx_pt = ((h_pt * 0.80).min(w_pt.max(h_pt * 0.64)).clamp(6.0, 96.0) * 10.0)
                    .round()
                    / 10.0;
                merged = true;
            }
        }
        if !merged {
            out.push(cur);
        }
    }
    out
}

fn sample_ink_color(rgb: &RgbImage, x: f64, y: f64, w: f64, h: f64) -> String {
    let (img_w, img_h) = rgb.dimensions();
    let x0 = (x.floor().max(0.0) as u32).min(img_w.saturating_sub(1));
    let y0 = (y.floor().max(0.0) as u32).min(img_h.saturating_sub(1));
    let x1 = ((x + w).ceil().max(1.0) as u32).clamp(x0 + 1, img_w);
    let y1 = ((y + h).ceil().max(1.0) as u32).clamp(y0 + 1, img_h);
    let step_x = ((x1 - x0) / 48).max(1);
    let step_y = ((y1 - y0) / 24).max(1);
    let mut pixels: Vec<(f32, [u8; 3])> = Vec::new();
    let mut py = y0;
    while py < y1 {
        let mut px = x0;
        while px < x1 {
            let p = rgb.get_pixel(px, py).0;
            let lum =
                0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2]);
            pixels.push((lum, p));
            px = px.saturating_add(step_x);
        }
        py = py.saturating_add(step_y);
    }
    if pixels.is_empty() {
        return "1A1A1A".into();
    }
    pixels.sort_by(|a, b| a.0.total_cmp(&b.0));
    let n = pixels.len();
    let lo = pixels[(n * 4) / 100].0;
    let mid = pixels[n / 2].0;
    let hi = pixels[((n * 96) / 100).min(n - 1)].0;
    let dark_ink = (mid - lo) >= (hi - mid);
    let (mut rs, mut gs, mut bs) = (Vec::new(), Vec::new(), Vec::new());
    for (lum, p) in &pixels {
        if (dark_ink && *lum <= lo) || (!dark_ink && *lum >= hi) {
            rs.push(p[0]);
            gs.push(p[1]);
            bs.push(p[2]);
        }
    }
    if rs.is_empty() {
        return "1A1A1A".into();
    }
    rs.sort_unstable();
    gs.sort_unstable();
    bs.sort_unstable();
    format!(
        "{:02X}{:02X}{:02X}",
        rs[rs.len() / 2],
        gs[gs.len() / 2],
        bs[bs.len() / 2]
    )
}

fn extract_page_inputs(workspace: &Path, page_id: &str, inputs: &[String]) -> Value {
    let mut out = Map::new();
    let lower_id = page_id.to_ascii_lowercase();
    for rel in inputs {
        let path = workspace.join(rel);
        let Ok(raw) = fs::read(&path) else { continue };
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            if let Some(slice) = slice_json_for_page(&parsed, page_id, &lower_id) {
                out.insert(rel.clone(), slice);
            } else if raw.len() <= MAX_INLINE_INPUT_BYTES {
                out.insert(rel.clone(), parsed);
            }
        } else if raw.len() <= MAX_INLINE_INPUT_BYTES {
            out.insert(rel.clone(), Value::String(text.to_string()));
        }
    }
    Value::Object(out)
}

fn slice_json_for_page(val: &Value, page_id: &str, lower_id: &str) -> Option<Value> {
    let matches_entry = |entry: &Value| -> bool {
        ["id", "page", "page_id", "slide", "slide_id"]
            .iter()
            .any(|k| {
                entry
                    .get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase() == lower_id)
            })
    };
    if let Some(arr) = val.as_array()
        && let Some(found) = arr.iter().find(|e| matches_entry(e))
    {
        return Some(found.clone());
    }
    let obj = val.as_object()?;
    if let Some((_, v)) = obj.iter().find(|(k, _)| k.eq_ignore_ascii_case(page_id)) {
        return Some(json!({ page_id: v }));
    }
    for key in ["pages", "slides"] {
        let Some(c) = obj.get(key) else { continue };
        if let Some(map) = c.as_object()
            && let Some((_, v)) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(page_id))
        {
            return Some(json!({ page_id: v }));
        }
        if let Some(arr) = c.as_array()
            && let Some(found) = arr.iter().find(|e| matches_entry(e))
        {
            return Some(found.clone());
        }
    }
    None
}

fn expected_reply_path(short_id: &str, page_id: &str, attempts: u32) -> String {
    format!("{}/reply-a{attempts}.txt", page_dir_rel(short_id, page_id))
}

/// Phase A + B of `workflow_driver(op="next")` in `direct` mode:
/// 1. Process any newly written page replies in parallel (build + render + QA);
/// 2. Emit single-owner jobs for unfinished pages, respecting `exclude_items`,
///    `limit`, and a byte cap so large decks never hit MCP payload truncation.
#[allow(clippy::too_many_arguments)]
pub fn step_direct(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    page_ids: &[String],
    shared_brief: &str,
    effort: &str,
    temperature: f64,
    limit: Option<usize>,
    exclude_items: &HashSet<String>,
) -> Result<Value> {
    // Phase A: consume completed replies in parallel.
    let mut pending: Vec<(String, DirectPageState, String)> = Vec::new();
    for pid in page_ids {
        let state = load_state(workspace, short_id, pid);
        if state.done {
            continue;
        }
        let reply_rel = expected_reply_path(short_id, pid, state.attempts);
        if !state.consumed_outputs.contains(&reply_rel) && workspace.join(&reply_rel).is_file() {
            pending.push((pid.clone(), state, reply_rel));
        }
    }
    if !pending.is_empty() {
        let results: Vec<Result<()>> = std::thread::scope(|scope| {
            let handles: Vec<_> = pending
                .into_iter()
                .map(|(pid, state, reply_rel)| {
                    scope.spawn(move || {
                        process_page_reply(workspace, short_id, coordinator, &pid, state, reply_rel)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| eyre!("direct page reply thread panicked"))?
                })
                .collect()
        });
        for r in results {
            r?;
        }
    }

    // Phase B: build next jobs for unfinished pages.
    let mut jobs = Vec::new();
    let mut jobs_bytes = 0usize;
    let mut excluded_unfinished = 0usize;
    let mut has_more = false;
    let mut page_summaries = Vec::with_capacity(page_ids.len());
    let mut all_done = true;

    for pid in page_ids {
        let state = load_state(workspace, short_id, pid);
        let qa_issues = state
            .last_qa
            .as_ref()
            .and_then(|q| q["hard_issues"].as_array())
            .map(Vec::len)
            .unwrap_or(0);
        page_summaries.push(json!({
            "id": pid,
            "done": state.done,
            "turn": state.turn,
            "attempts": state.attempts,
            "hard_issues": qa_issues,
            "last_error": state.last_error
        }));
        if state.done {
            continue;
        }
        all_done = false;
        if exclude_items.contains(pid.as_str()) {
            excluded_unfinished += 1;
            continue;
        }
        if limit.is_some_and(|max| jobs.len() >= max) {
            has_more = true;
            continue;
        }
        let prep = load_prep(workspace, short_id, pid)?;
        let phase = match state.turn {
            0 => "build",
            1 => "polish",
            _ => "final_polish",
        };
        let (attachments, prompt) =
            build_direct_prompt(workspace, &prep, &state, phase, shared_brief);
        let output_path = expected_reply_path(short_id, pid, state.attempts);
        let max_out = 16384u32;

        let job = json!({
            "item": pid,
            "phase": phase,
            "role": "author",
            "identity": format!("session:direct-{short_id}-{pid}"),
            "serial_group": Value::Null,
            "system_instructions": DIRECT_SYSTEM_PROMPT,
            "attachments": attachments,
            "prompt": prompt,
            "allowed_tools": [],
            "max_model_calls": 1,
            "fresh_session": true,
            "effort": effort,
            "temperature": temperature,
            "max_output_tokens": max_out,
            "output_path": output_path,
            "state_key": format!("direct:{pid}:{phase}:a{}", state.attempts)
        });
        let est_bytes = serde_json::to_string(&job).map_or(0, |s| s.len());
        if !jobs.is_empty() && jobs_bytes + est_bytes > MAX_NEXT_JOBS_BYTES {
            has_more = true;
            continue;
        }
        jobs_bytes += est_bytes;
        jobs.push(job);
    }

    Ok(json!({
        "done": all_done,
        "blocked": !all_done && jobs.is_empty() && excluded_unfinished == 0,
        "has_more": has_more,
        "jobs": jobs,
        "summary": {
            "mode": "direct",
            "pages": page_summaries
        }
    }))
}

fn process_page_reply(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    page_id: &str,
    mut state: DirectPageState,
    reply_rel: String,
) -> Result<()> {
    let raw = fs::read_to_string(workspace.join(&reply_rel))
        .wrap_err_with(|| format!("read `{reply_rel}`"))?;
    let attempt = state.attempts;
    state.attempts += 1;
    state.consumed_outputs.push(reply_rel);

    let prep = load_prep(workspace, short_id, page_id)?;
    let parsed = match extract_json_object(&raw) {
        Ok(v) => v,
        Err(err) => {
            state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
            if state.attempts >= MAX_ATTEMPTS && state.last_spec_path.is_some() {
                state.done = true;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
    };

    // Fast path: on polish turns, model says `{"done": true}` with no patch.
    let explicit_done = parsed.get("done").and_then(Value::as_bool) == Some(true);
    let has_patch = parsed.get("texts").is_some()
        || parsed.get("upsert_texts").is_some()
        || parsed.get("remove_texts").is_some()
        || parsed.get("shapes").is_some()
        || parsed.get("upsert_shapes").is_some()
        || parsed.get("remove_shapes").is_some()
        || parsed.get("artwork").is_some()
        || parsed.get("upsert_artwork").is_some()
        || parsed.get("remove_artwork").is_some()
        || parsed.get("upsert").is_some();

    if explicit_done && !has_patch && state.last_spec_path.is_some() {
        let hard_issues = state
            .last_qa
            .as_ref()
            .and_then(|q| q["hard_issues"].as_array())
            .map(Vec::len)
            .unwrap_or(0);
        if hard_issues == 0 || state.turn + 1 >= MAX_TURNS {
            state.done = true;
            state.last_error = None;
            return save_state(workspace, short_id, page_id, &state);
        }
    }

    let prev_author: Option<Value> = state
        .last_author_path
        .as_deref()
        .and_then(|p| fs::read(workspace.join(p)).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .or_else(|| {
            if !prep.ocr_lines.is_empty() {
                Some(seed_ocr_author(&prep))
            } else {
                None
            }
        });

    let mut merged_author = merge_author_spec(prev_author, parsed);
    let dir_rel = page_dir_rel(short_id, page_id);
    let normalized_spec =
        match author_to_runtime_spec(workspace, &prep, &dir_rel, &mut merged_author) {
            Ok(s) => s,
            Err(err) => {
                state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
                if state.attempts >= MAX_ATTEMPTS && state.last_spec_path.is_some() {
                    state.done = true;
                }
                return save_state(workspace, short_id, page_id, &state);
            }
        };

    let author_rel = format!("{dir_rel}/author-a{attempt}.json");
    let spec_rel = format!("{dir_rel}/spec-a{attempt}.json");
    fs::write(
        workspace.join(&author_rel),
        serde_json::to_vec_pretty(&merged_author)?,
    )?;
    fs::write(
        workspace.join(&spec_rel),
        serde_json::to_vec_pretty(&normalized_spec)?,
    )?;

    let out_dir_rel = format!("{dir_rel}/build-a{attempt}");
    let built = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "build",
            "spec": spec_rel,
            "output": out_dir_rel
        }),
        Some(coordinator),
    )?;
    if built["tool_success"] == false {
        state.last_error = Some(truncate_str(&built.to_string(), MAX_ERROR_CHARS));
        if state.attempts >= MAX_ATTEMPTS && state.last_spec_path.is_some() {
            state.done = true;
        }
        return save_state(workspace, short_id, page_id, &state);
    }

    let editable_pptx = format!("{out_dir_rel}/editable.pptx");
    let blank_pptx = format!("{out_dir_rel}/blank.pptx");
    let render_dir = format!("{out_dir_rel}/render");
    let blank_render_dir = format!("{out_dir_rel}/blank-render");
    let _ = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "render",
            "input": editable_pptx,
            "output": render_dir,
            "width": PREVIEW_WIDTH
        }),
        Some(coordinator),
    )?;
    let _ = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "render",
            "input": blank_pptx,
            "output": blank_render_dir,
            "width": PREVIEW_WIDTH
        }),
        Some(coordinator),
    )?;

    let render_png = workspace.join(format!("{render_dir}/slide-001.png"));
    let render_jpg_rel = format!("{dir_rel}/render-a{attempt}.jpg");
    if render_png.is_file() {
        let img = image::open(&render_png)?;
        save_ruler_overlay_jpeg(
            &img.to_rgb8(),
            &workspace.join(&render_jpg_rel),
            PREVIEW_WIDTH,
            prep.canvas.width_px.round().max(1.0) as u32,
            prep.canvas.height_px.round().max(1.0) as u32,
        )?;
    }

    let blank_png = workspace.join(format!("{blank_render_dir}/slide-001.png"));
    let blank_jpg_rel = format!("{dir_rel}/blank-a{attempt}.jpg");
    let blank_opt = if blank_png.is_file() {
        let img = image::open(&blank_png)?;
        save_jpeg_preview(&img, &workspace.join(&blank_jpg_rel), PREVIEW_WIDTH)?;
        Some(blank_jpg_rel)
    } else {
        None
    };

    // Inspect fonts & run fast deterministic QA.
    let inspect = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "inspect", "input": editable_pptx }),
        Some(coordinator),
    )
    .unwrap_or(Value::Null);
    let qa = run_deterministic_qa(&prep, &normalized_spec, &inspect);

    state.turn += 1;
    state.last_error = None;
    state.last_author_path = Some(author_rel);
    state.last_spec_path = Some(spec_rel);
    state.last_render_jpg = Some(render_jpg_rel);
    state.last_blank_jpg = blank_opt;
    state.last_qa = Some(qa.clone());

    let hard_issues = qa["hard_issues"].as_array().map(Vec::len).unwrap_or(0);
    if (explicit_done && hard_issues == 0)
        || (state.turn >= 2 && hard_issues == 0)
        || state.turn >= MAX_TURNS
        || state.attempts >= MAX_ATTEMPTS
    {
        state.done = true;
    }

    save_state(workspace, short_id, page_id, &state)
}

fn merge_author_spec(prev: Option<Value>, patch: Value) -> Value {
    let Some(pobj) = patch.as_object() else {
        return prev.unwrap_or(patch);
    };
    let Some(mut base) = prev.and_then(|v| v.as_object().cloned()) else {
        // Turn 1: normalize top-level keys into canonical `texts`, `shapes`, `artwork`.
        let mut out = Map::new();
        let texts = pobj
            .get("texts")
            .or_else(|| pobj.get("upsert_texts"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let shapes = pobj
            .get("shapes")
            .or_else(|| pobj.get("native_shapes"))
            .or_else(|| pobj.get("upsert_shapes"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let artwork = pobj
            .get("artwork")
            .or_else(|| pobj.get("artwork_layers"))
            .or_else(|| pobj.get("upsert_artwork"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        if let Some(st) = pobj.get("styles") {
            out.insert("styles".into(), st.clone());
        }
        out.insert("texts".into(), texts);
        out.insert("shapes".into(), shapes);
        out.insert("artwork".into(), artwork);
        return Value::Object(out);
    };

    // Merge optional styles.
    for skey in ["styles", "styles_upsert"] {
        if let Some(ps) = pobj.get(skey).and_then(Value::as_object) {
            let entry = base
                .entry("styles".to_string())
                .or_insert_with(|| json!({}));
            if let Some(bm) = entry.as_object_mut() {
                for (k, v) in ps {
                    bm.insert(k.clone(), v.clone());
                }
            }
        }
    }

    // Merge `texts` by `id`.
    if let Some(full) = pobj.get("texts").and_then(Value::as_array) {
        base.insert("texts".into(), Value::Array(full.clone()));
    } else {
        let rm = id_set(pobj.get("remove_texts").or_else(|| pobj.get("remove")));
        let up = pobj
            .get("upsert_texts")
            .or_else(|| pobj.get("upsert"))
            .and_then(Value::as_array);
        let cur = base
            .get("texts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        base.insert("texts".into(), Value::Array(merge_by_id(cur, up, &rm)));
    }

    // Merge `shapes` by `id`.
    if let Some(full) = pobj
        .get("shapes")
        .or_else(|| pobj.get("native_shapes"))
        .and_then(Value::as_array)
    {
        if pobj.get("replace_shapes").and_then(Value::as_bool) == Some(true) {
            base.insert("shapes".into(), Value::Array(full.clone()));
        } else {
            let rm = id_set(pobj.get("remove_shapes"));
            let cur = base
                .get("shapes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            base.insert(
                "shapes".into(),
                Value::Array(merge_by_id(cur, Some(full), &rm)),
            );
        }
    } else if pobj.contains_key("upsert_shapes") || pobj.contains_key("remove_shapes") {
        let rm = id_set(pobj.get("remove_shapes"));
        let up = pobj.get("upsert_shapes").and_then(Value::as_array);
        let cur = base
            .get("shapes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        base.insert("shapes".into(), Value::Array(merge_by_id(cur, up, &rm)));
    }

    // Merge `artwork` by `id`.
    if let Some(full) = pobj
        .get("artwork")
        .or_else(|| pobj.get("artwork_layers"))
        .and_then(Value::as_array)
    {
        if pobj.get("replace_artwork").and_then(Value::as_bool) == Some(true) {
            base.insert("artwork".into(), Value::Array(full.clone()));
        } else {
            let rm = id_set(pobj.get("remove_artwork"));
            let cur = base
                .get("artwork")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            base.insert(
                "artwork".into(),
                Value::Array(merge_by_id(cur, Some(full), &rm)),
            );
        }
    } else if pobj.contains_key("upsert_artwork") || pobj.contains_key("remove_artwork") {
        let rm = id_set(pobj.get("remove_artwork"));
        let up = pobj.get("upsert_artwork").and_then(Value::as_array);
        let cur = base
            .get("artwork")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        base.insert("artwork".into(), Value::Array(merge_by_id(cur, up, &rm)));
    }

    Value::Object(base)
}

fn id_set(val: Option<&Value>) -> BTreeSet<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn merge_by_id(
    mut current: Vec<Value>,
    upserts: Option<&Vec<Value>>,
    removes: &BTreeSet<String>,
) -> Vec<Value> {
    if !removes.is_empty() {
        current.retain(|v| {
            v.get("id")
                .and_then(Value::as_str)
                .is_none_or(|id| !removes.contains(id))
        });
    }
    if let Some(ups) = upserts {
        for item in ups {
            let Some(iobj) = item.as_object() else {
                continue;
            };
            let id = iobj.get("id").and_then(Value::as_str);
            if let Some(id) = id
                && let Some(existing) = current
                    .iter_mut()
                    .find(|v| v.get("id").and_then(Value::as_str) == Some(id))
                && let Some(eobj) = existing.as_object_mut()
            {
                for (k, v) in iobj {
                    if v.is_null() {
                        eobj.remove(k);
                    } else {
                        eobj.insert(k.clone(), v.clone());
                    }
                }
                continue;
            }
            current.push(item.clone());
        }
    }
    current
}

/// Estimate visual width in em-units for mixed CJK + Latin strings.
fn estimate_em_chars(text: &str) -> f64 {
    let mut em = 0.0f64;
    for ch in text.chars() {
        if ch.is_ascii() {
            if ch.is_ascii_whitespace()
                || matches!(ch, '.' | ',' | ':' | ';' | '!' | '|' | '\'' | '`')
            {
                em += 0.30;
            } else if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
                em += 0.62;
            } else {
                em += 0.52;
            }
        } else if matches!(ch, '•' | '·' | '・') {
            em += 0.45;
        } else {
            em += 1.0;
        }
    }
    em
}

/// Build an objective OCR-seeded Turn-1 author object (exact OCR text boxes,
/// sampled ink colors, calibrated font sizes, and measured tilt rotations —
/// ZERO guessed shapes or artwork).
fn seed_ocr_author(prep: &DirectPagePrep) -> Value {
    let cw = prep.canvas.width_px;
    let ch = prep.canvas.height_px;
    let mut texts = Vec::with_capacity(prep.ocr_lines.len());
    for (idx, line) in prep.ocr_lines.iter().enumerate() {
        let [x, y, w, h] = line.box_px;
        let pad_w = (w * 0.08).clamp(10.0, 48.0);
        let pad_y = (h * 0.14).clamp(4.0, 14.0);
        let rotated = line.rotation.abs() >= 4.0;
        let (bx, by, bw, bh) = if rotated {
            let nx = (x - pad_w * 0.5).clamp(0.0, (cw - 2.0).max(0.0));
            let ny = (y - pad_y * 0.5).clamp(0.0, (ch - 2.0).max(0.0));
            (
                nx,
                ny,
                (w + pad_w).min(cw - nx).max(2.0),
                (h + pad_y).min(ch - ny).max(2.0),
            )
        } else {
            // Never shift left onto vertical accent bars or icons.
            let nx = x.clamp(0.0, (cw - 2.0).max(0.0));
            let ny = (y - pad_y * 0.5).clamp(0.0, (ch - 2.0).max(0.0));
            (
                nx,
                ny,
                (w + pad_w).min(cw - nx).max(2.0),
                (h + pad_y).min(ch - ny).max(2.0),
            )
        };
        let mut item = json!({
            "id": format!("t{:02}", idx + 1),
            "text": line.text,
            "box": [bx.round(), by.round(), bw.round(), bh.round()],
            "size_pt": line.approx_pt,
            "color": line.color,
            "bold": line.approx_pt >= 18.0,
            "italic": false,
            "align": if rotated { "center" } else { "left" },
            "wrap": false,
            "font": "Noto Sans SC"
        });
        if rotated {
            item["rotation"] = json!(line.rotation);
        }
        texts.push(item);
    }
    json!({
        "texts": texts,
        "shapes": [],
        "artwork": []
    })
}

fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let h: String = hex
        .trim()
        .trim_start_matches('#')
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(6)
        .collect();
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Fraction of `crop` covered by OCR line bounding boxes (used to reject
/// pure-text labels mistakenly placed in `artwork`).
fn ocr_coverage_fraction(crop: [u32; 4], ocr_lines: &[MeasuredLine]) -> f64 {
    let area = (f64::from(crop[2]) * f64::from(crop[3])).max(1.0);
    let cx0 = f64::from(crop[0]);
    let cy0 = f64::from(crop[1]);
    let cx1 = cx0 + f64::from(crop[2]);
    let cy1 = cy0 + f64::from(crop[3]);
    let mut covered = 0.0f64;
    for l in ocr_lines {
        let (ox0, oy0, ox1, oy1) = if let Some(q) = l.quad {
            (
                q.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min),
                q.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min),
                q.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max),
                q.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max),
            )
        } else {
            (
                l.box_px[0],
                l.box_px[1],
                l.box_px[0] + l.box_px[2],
                l.box_px[1] + l.box_px[3],
            )
        };
        let ix = cx1.min(ox1) - cx0.max(ox0);
        let iy = cy1.min(oy1) - cy0.max(oy0);
        if ix > 0.0 && iy > 0.0 {
            covered += ix * iy;
        }
    }
    (covered / area).min(1.0)
}

/// Snap a model-declared pictorial artwork crop to its exact connected pixel
/// ink contour in `ref_rgb`, respecting declared filled container shapes,
/// external connector shapes, and external OCR text boxes as hard barriers.
fn snap_artwork_crop_to_ink(
    ref_rgb: &RgbImage,
    prep: &DirectPagePrep,
    initial: [u32; 4],
    clean_shapes: &[Value],
    text_boxes: &[[u32; 4]],
) -> [u32; 4] {
    let (img_w, img_h) = ref_rgb.dimensions();
    if img_w < 8 || img_h < 8 {
        return initial;
    }
    let slide_area = (f64::from(img_w) * f64::from(img_h)).max(1.0);
    let [ix0, iy0, iw, ih] = initial;
    let ix1 = (ix0 + iw).min(img_w);
    let iy1 = (iy0 + ih).min(img_h);
    if ix1 <= ix0 || iy1 <= iy0 {
        return initial;
    }

    let mut bg_colors: Vec<[u8; 3]> = Vec::new();
    if let Some(c) = prep.canvas_color.as_deref().and_then(parse_hex_rgb) {
        bg_colors.push(c);
    } else {
        bg_colors.push([248, 248, 248]);
    }

    // Separate enclosing container shapes (clamp ROI inside!) vs non-enclosing
    // containers & external connectors (hard walls stopping BFS).
    let mut enclosing_clamp: Option<[u32; 4]> = None;
    let mut wall_rects: Vec<[u32; 4]> = Vec::new();
    for s in clean_shapes {
        let Some(ba) = s["box"].as_array().filter(|a| a.len() == 4) else {
            continue;
        };
        let sx0 = ba[0].as_f64().unwrap_or(0.0).floor().max(0.0) as u32;
        let sy0 = ba[1].as_f64().unwrap_or(0.0).floor().max(0.0) as u32;
        let sw = ba[2].as_f64().unwrap_or(0.0).ceil().max(1.0) as u32;
        let sh = ba[3].as_f64().unwrap_or(0.0).ceil().max(1.0) as u32;
        let sx1 = (sx0 + sw).min(img_w);
        let sy1 = (sy0 + sh).min(img_h);
        let color = s["color"].as_str().unwrap_or("none");
        let is_filled = !color.eq_ignore_ascii_case("none");
        let is_connector = !is_filled || s.get("path").is_some();

        if is_filled && sw >= 100 && sh >= 50 {
            let encloses = sx0 <= ix0 + 8 && sy0 <= iy0 + 8 && sx1 + 8 >= ix1 && sy1 + 8 >= iy1;
            if encloses {
                let inset = 6u32;
                let cx0 = (sx0 + inset).min(img_w.saturating_sub(1));
                let cy0 = (sy0 + inset).min(img_h.saturating_sub(1));
                let cx1 = sx1.saturating_sub(inset).max(cx0 + 1);
                let cy1 = sy1.saturating_sub(inset).max(cy0 + 1);
                let area = u64::from(cx1 - cx0) * u64::from(cy1 - cy0);
                let better = enclosing_clamp.is_none_or(|prev| {
                    area < u64::from(prev[2] - prev[0]) * u64::from(prev[3] - prev[1])
                });
                if better {
                    enclosing_clamp = Some([cx0, cy0, cx1, cy1]);
                    if let Some(rgb) = parse_hex_rgb(color) {
                        bg_colors.push(rgb);
                    }
                }
            } else {
                // Non-enclosing filled card/banner: hard wall.
                let ox = sx1.min(ix1).saturating_sub(sx0.max(ix0));
                let oy = sy1.min(iy1).saturating_sub(sy0.max(iy0));
                let overlap_frac =
                    (f64::from(ox) * f64::from(oy)) / (f64::from(sw) * f64::from(sh)).max(1.0);
                if overlap_frac < 0.35 {
                    wall_rects.push([sx0, sy0, sx1, sy1]);
                }
            }
        } else if is_connector {
            let ox = sx1.min(ix1).saturating_sub(sx0.max(ix0));
            let oy = sy1.min(iy1).saturating_sub(sy0.max(iy0));
            let overlap_frac =
                (f64::from(ox) * f64::from(oy)) / (f64::from(sw) * f64::from(sh)).max(1.0);
            if overlap_frac < 0.25 {
                wall_rects.push([sx0, sy0, sx1, sy1]);
            }
        }
    }

    let max_ex = ((f64::from(iw) * 0.45).clamp(80.0, 280.0)).round() as u32;
    let max_ey = ((f64::from(ih) * 0.45).clamp(80.0, 240.0)).round() as u32;
    let mut roi_x0 = ix0.saturating_sub(max_ex);
    let mut roi_y0 = iy0.saturating_sub(max_ey);
    let mut roi_x1 = (ix1 + max_ex).min(img_w);
    let mut roi_y1 = (iy1 + max_ey).min(img_h);
    if let Some([cx0, cy0, cx1, cy1]) = enclosing_clamp {
        roi_x0 = roi_x0.max(cx0);
        roi_y0 = roi_y0.max(cy0);
        roi_x1 = roi_x1.min(cx1);
        roi_y1 = roi_y1.min(cy1);
    }
    if roi_x1 <= roi_x0 + 4 || roi_y1 <= roi_y0 + 4 {
        return initial;
    }

    let rw = (roi_x1 - roi_x0) as usize;
    let rh = (roi_y1 - roi_y0) as usize;
    let mut barrier = vec![false; rw * rh];
    let mut mark_rect = |x0: u32, y0: u32, x1: u32, y1: u32, keep_initial_clear: bool| {
        let bx0 = x0.max(roi_x0);
        let by0 = y0.max(roi_y0);
        let bx1 = x1.min(roi_x1);
        let by1 = y1.min(roi_y1);
        for y in by0..by1 {
            let row = (y - roi_y0) as usize * rw;
            for x in bx0..bx1 {
                if keep_initial_clear && x >= ix0 && x < ix1 && y >= iy0 && y < iy1 {
                    continue;
                }
                barrier[row + (x - roi_x0) as usize] = true;
            }
        }
    };
    for &[wx0, wy0, wx1, wy1] in &wall_rects {
        mark_rect(wx0, wy0, wx1, wy1, false);
    }
    // External OCR text boxes act as hard walls (never bleed into neighboring paragraphs).
    for tb in text_boxes {
        let tx0 = tb[0].saturating_sub(3);
        let ty0 = tb[1].saturating_sub(3);
        let tx1 = (tb[0] + tb[2] + 3).min(img_w);
        let ty1 = (tb[1] + tb[3] + 3).min(img_h);
        let tcx = tb[0] + tb[2] / 2;
        let tcy = tb[1] + tb[3] / 2;
        let center_inside = tcx >= ix0 && tcx < ix1 && tcy >= iy0 && tcy < iy1;
        if !center_inside {
            mark_rect(tx0, ty0, tx1, ty1, true);
        }
    }

    let is_ink = |x: u32, y: u32| -> bool {
        let p = ref_rgb.get_pixel(x, y).0;
        bg_colors.iter().all(|bg| {
            let d = (i32::from(p[0]) - i32::from(bg[0])).abs()
                + (i32::from(p[1]) - i32::from(bg[1])).abs()
                + (i32::from(p[2]) - i32::from(bg[2])).abs();
            d > 26
        })
    };
    let in_any_ocr = |x: u32, y: u32| -> bool {
        text_boxes
            .iter()
            .any(|tb| x >= tb[0] && x < tb[0] + tb[2] && y >= tb[1] && y < tb[1] + tb[3])
    };

    let mut visited = vec![false; rw * rh];
    let mut queue: VecDeque<(u32, u32)> = VecDeque::new();

    // Seed from non-OCR ink pixels inside the model's initial box.
    let sx0 = ix0.max(roi_x0);
    let sy0 = iy0.max(roi_y0);
    let sx1 = ix1.min(roi_x1);
    let sy1 = iy1.min(roi_y1);
    for y in sy0..sy1 {
        let row = (y - roi_y0) as usize * rw;
        for x in sx0..sx1 {
            let idx = row + (x - roi_x0) as usize;
            if !barrier[idx] && !in_any_ocr(x, y) && is_ink(x, y) {
                visited[idx] = true;
                queue.push_back((x, y));
            }
        }
    }
    if queue.is_empty() {
        return initial;
    }

    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    while let Some((x, y)) = queue.pop_front() {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
        let nx0 = x.saturating_sub(2).max(roi_x0);
        let ny0 = y.saturating_sub(2).max(roi_y0);
        let nx1 = (x + 2).min(roi_x1 - 1);
        let ny1 = (y + 2).min(roi_y1 - 1);
        for ny in ny0..=ny1 {
            let row = (ny - roi_y0) as usize * rw;
            for nx in nx0..=nx1 {
                let idx = row + (nx - roi_x0) as usize;
                if !visited[idx] && !barrier[idx] && is_ink(nx, ny) {
                    visited[idx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }
    if min_x > max_x || min_y > max_y {
        return initial;
    }

    let pad = 6u32;
    let mut out_x0 = min_x.saturating_sub(pad);
    let mut out_y0 = min_y.saturating_sub(pad);
    let mut out_x1 = (max_x + 1 + pad).min(img_w);
    let mut out_y1 = (max_y + 1 + pad).min(img_h);
    if let Some([cx0, cy0, cx1, cy1]) = enclosing_clamp {
        out_x0 = out_x0.max(cx0);
        out_y0 = out_y0.max(cy0);
        out_x1 = out_x1.min(cx1);
        out_y1 = out_y1.min(cy1);
    }
    let out_w = out_x1.saturating_sub(out_x0).max(2);
    let out_h = out_y1.saturating_sub(out_y0).max(2);
    if (f64::from(out_w) * f64::from(out_h)) / slide_area > 0.42 {
        return initial;
    }
    [out_x0, out_y0, out_w, out_h]
}

fn author_to_runtime_spec(
    workspace: &Path,
    prep: &DirectPagePrep,
    dir_rel: &str,
    author: &mut Value,
) -> Result<Value> {
    let cw = prep.canvas.width_px;
    let ch = prep.canvas.height_px;
    let cw_u = cw.round().max(1.0) as u32;
    let ch_u = ch.round().max(1.0) as u32;
    let slide_area = (cw * ch).max(1.0);

    let mut styles = Map::new();
    if let Some(raw_styles) = author.get("styles").and_then(Value::as_object) {
        for (k, v) in raw_styles {
            if let Some(so) = v.as_object() {
                styles.insert(k.clone(), normalize_style(so));
            }
        }
    }

    let mut used_text_ids = BTreeSet::new();
    let mut copy_map = Map::new();
    let mut clean_texts = Vec::new();
    let raw_texts = author
        .get("texts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for (idx, tval) in raw_texts.iter().enumerate() {
        let Some(tobj) = tval.as_object() else {
            continue;
        };
        // Support inline multi-color `runs`: concatenate run texts if `text` omitted.
        let mut clean_runs = Vec::new();
        let mut runs_concat = String::new();
        if let Some(rarr) = tobj.get("runs").and_then(Value::as_array) {
            for rv in rarr {
                let Some(ro) = rv.as_object() else { continue };
                let Some(rt) = ro.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if rt.is_empty() {
                    continue;
                }
                runs_concat.push_str(rt);
                let mut r_item = Map::new();
                r_item.insert("text".into(), json!(rt));
                if let Some(c) = ro.get("color").and_then(Value::as_str) {
                    r_item.insert("color".into(), json!(normalize_hex_color(c)));
                }
                if let Some(b) = ro.get("bold").and_then(Value::as_bool) {
                    r_item.insert("bold".into(), json!(b));
                }
                if let Some(i) = ro.get("italic").and_then(Value::as_bool) {
                    r_item.insert("italic".into(), json!(i));
                }
                if let Some(sz) = ro
                    .get("size_pt")
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite() && *n > 0.0)
                {
                    r_item.insert("size_pt".into(), json!(sz.clamp(5.0, 200.0)));
                }
                if let Some(f) = ro.get("font").and_then(Value::as_str) {
                    r_item.insert("font".into(), json!(normalize_font_name(f)));
                }
                clean_runs.push(Value::Object(r_item));
            }
        }
        let text = if !runs_concat.is_empty() {
            runs_concat
        } else {
            tobj.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        if text.trim().is_empty() {
            continue;
        }
        let Some(raw_box) = tobj
            .get("box")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 4)
        else {
            continue;
        };
        let (Some(mut x), Some(mut y), Some(mut w), Some(mut h)) = (
            raw_box[0].as_f64(),
            raw_box[1].as_f64(),
            raw_box[2].as_f64(),
            raw_box[3].as_f64(),
        ) else {
            continue;
        };
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
            continue;
        }
        x = x.clamp(0.0, (cw - 2.0).max(0.0));
        y = y.clamp(0.0, (ch - 2.0).max(0.0));
        w = w.min(cw - x).max(2.0);
        h = h.min(ch - y).max(2.0);

        let base_id = tobj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("t{:02}", idx + 1));
        let mut id = base_id.clone();
        let mut sfx = 2u32;
        while !used_text_ids.insert(id.clone()) {
            id = format!("{base_id}-{sfx}");
            sfx += 1;
        }

        // Resolve style: either named `style` in `styles` map, or synthesize from inline fields.
        let style_name = if let Some(sn) = tobj.get("style").and_then(Value::as_str)
            && styles.contains_key(sn)
        {
            sn.to_string()
        } else {
            let sname = format!("auto_{id}");
            styles.insert(sname.clone(), normalize_style(tobj));
            sname
        };

        let mut item = Map::new();
        item.insert("id".into(), json!(id));
        item.insert("style".into(), json!(style_name));
        item.insert("text".into(), json!(text));
        item.insert(
            "box".into(),
            json!([x.round(), y.round(), w.round(), h.round()]),
        );
        if let Some(rot) = tobj
            .get("rotation")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && v.abs() < 360.0 && *v != 0.0)
        {
            item.insert("rotation".into(), json!(rot));
        }
        if !clean_runs.is_empty() {
            item.insert("runs".into(), Value::Array(clean_runs));
        }
        // Apply any inline overrides when a named style was referenced.
        if tobj.get("style").and_then(Value::as_str).is_some() {
            let mut fmt = Map::new();
            if let Some(c) = tobj.get("color").and_then(Value::as_str) {
                fmt.insert("color".into(), json!(normalize_hex_color(c)));
            }
            if let Some(sz) = tobj
                .get("size_pt")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
            {
                fmt.insert("size_pt".into(), json!(sz.clamp(5.0, 200.0)));
            }
            for k in ["bold", "italic", "wrap"] {
                if let Some(b) = tobj.get(k).and_then(Value::as_bool) {
                    fmt.insert(k.into(), json!(b));
                }
            }
            for k in ["align", "anchor"] {
                if let Some(s) = tobj.get(k).and_then(Value::as_str) {
                    fmt.insert(k.into(), json!(s));
                }
            }
            if !fmt.is_empty() {
                item.insert("format".into(), Value::Object(fmt));
            }
        }
        copy_map.insert(id, json!(text));
        clean_texts.push(Value::Object(item));
    }

    if clean_texts.is_empty() {
        bail!("slide spec produced zero valid text boxes");
    }

    // Normalize native vector shapes (full DrawingML primitives + pure-Rust `repeat` expansion).
    let mut used_layer_ids = BTreeSet::new();
    let mut clean_shapes = Vec::new();
    if let Some(raw_shapes) = author.get("shapes").and_then(Value::as_array) {
        let expanded_shapes = expand_repeated_shapes(raw_shapes);
        for (idx, sval) in expanded_shapes.iter().enumerate() {
            let Some(sobj) = sval.as_object() else {
                continue;
            };
            let Some(raw_box) = sobj
                .get("box")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 4)
            else {
                continue;
            };
            let (Some(mut x), Some(mut y), Some(mut w), Some(mut h)) = (
                raw_box[0].as_f64(),
                raw_box[1].as_f64(),
                raw_box[2].as_f64(),
                raw_box[3].as_f64(),
            ) else {
                continue;
            };
            if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
                continue;
            }
            x = x.clamp(0.0, (cw - 2.0).max(0.0));
            y = y.clamp(0.0, (ch - 2.0).max(0.0));
            w = w.min(cw - x).max(2.0);
            h = h.min(ch - y).max(2.0);

            let base_id = sobj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("sh{:02}", idx + 1));
            let mut id = base_id.clone();
            let mut sfx = 2u32;
            while !used_layer_ids.insert(id.clone()) {
                id = format!("{base_id}-{sfx}");
                sfx += 1;
            }

            let raw_color = sobj
                .get("color")
                .or_else(|| sobj.get("fill"))
                .and_then(Value::as_str)
                .unwrap_or("none");
            let color = if matches!(
                raw_color.trim().to_ascii_lowercase().as_str(),
                "" | "none" | "transparent"
            ) {
                "none".to_string()
            } else {
                normalize_hex_color(raw_color)
            };
            let preset = sobj
                .get("preset")
                .and_then(Value::as_str)
                .map(normalize_shape_preset)
                .unwrap_or("roundRect");

            let mut item = Map::new();
            item.insert("id".into(), json!(id));
            item.insert("preset".into(), json!(preset));
            item.insert(
                "box".into(),
                json!([x.round(), y.round(), w.round(), h.round()]),
            );
            item.insert("color".into(), json!(color));
            if let Some(bc) = sobj
                .get("border_color")
                .or_else(|| sobj.get("stroke"))
                .and_then(Value::as_str)
                .filter(|s| {
                    let l = s.trim().to_ascii_lowercase();
                    !l.is_empty() && l != "none" && l != "transparent"
                })
            {
                item.insert("border_color".into(), json!(normalize_hex_color(bc)));
                let bpt = sobj
                    .get("border_pt")
                    .or_else(|| sobj.get("stroke_pt"))
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(1.25)
                    .clamp(0.25, 24.0);
                item.insert("border_pt".into(), json!(bpt));
            }
            if let Some(d) = sobj.get("dash").and_then(Value::as_str).filter(|d| {
                matches!(
                    *d,
                    "solid" | "dash" | "dot" | "dashDot" | "sysDash" | "sysDot" | "lgDash"
                )
            }) {
                item.insert("dash".into(), json!(d));
            }
            for ek in ["head_end", "tail_end"] {
                if let Some(ev) = sobj.get(ek).and_then(Value::as_str).filter(|e| {
                    matches!(
                        *e,
                        "none" | "triangle" | "stealth" | "diamond" | "oval" | "arrow"
                    )
                }) {
                    item.insert(ek.into(), json!(ev));
                }
            }
            if let Some(p) = sobj
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                item.insert("path".into(), json!(p));
            }
            if let Some(cr) = sobj
                .get("corner_radius_pt")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && (0.0..=200.0).contains(v))
            {
                item.insert("corner_radius_pt".into(), json!(cr));
            }
            if let Some(z) = sobj.get("z").and_then(Value::as_i64) {
                item.insert("z".into(), json!(z.clamp(-1000, 1000)));
            }
            if let Some(rot) = sobj
                .get("rotation")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && v.abs() < 360.0 && *v != 0.0)
            {
                item.insert("rotation".into(), json!(rot));
            }
            clean_shapes.push(Value::Object(item));
        }
    }

    // Normalize artwork layers with tight OCR + rotated-quad exclusions.
    let ref_rel = relative_from_dir(dir_rel, &prep.ref_path);
    let mut text_boxes: Vec<[u32; 4]> = Vec::new();
    let mut text_quads: Vec<[[f64; 2]; 4]> = Vec::new();
    let push_box = |boxes: &mut Vec<[u32; 4]>, b: [f64; 4], pad: u32| {
        let x0 = (b[0].floor().max(0.0) as u32).saturating_sub(pad);
        let y0 = (b[1].floor().max(0.0) as u32).saturating_sub(pad);
        let x1 = ((b[0] + b[2]).ceil().max(1.0) as u32 + pad).min(cw_u);
        let y1 = ((b[1] + b[3]).ceil().max(1.0) as u32 + pad).min(ch_u);
        if x1 > x0 && y1 > y0 {
            boxes.push([x0, y0, x1 - x0, y1 - y0]);
        }
    };
    for l in &prep.ocr_lines {
        if let Some(q) = l.quad {
            text_quads.push(q);
        } else {
            push_box(&mut text_boxes, l.box_px, 2);
        }
    }
    for t in &clean_texts {
        if let Some(arr) = t["box"].as_array().filter(|a| a.len() == 4)
            && let (Some(x), Some(y), Some(w), Some(h)) = (
                arr[0].as_f64(),
                arr[1].as_f64(),
                arr[2].as_f64(),
                arr[3].as_f64(),
            )
        {
            let covered = prep.ocr_lines.iter().any(|l| {
                let [ox, oy, ow, oh] = l.box_px;
                x.max(ox) < (x + w).min(ox + ow) && y.max(oy) < (y + h).min(oy + oh)
            });
            if !covered {
                push_box(&mut text_boxes, [x, y, (w * 0.88).max(4.0), h], 1);
            }
        }
    }

    let mut clean_artwork = Vec::new();
    let mut synced_author_art = Vec::new();
    let raw_art = author
        .get("artwork")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let ref_rgb_opt: Option<RgbImage> = if prep.is_raw_image && !raw_art.is_empty() {
        image::open(workspace.join(&prep.ref_path))
            .ok()
            .map(|i| i.to_rgb8())
    } else {
        None
    };

    for (idx, aval) in raw_art.iter().enumerate() {
        let Some(aobj) = aval.as_object() else {
            continue;
        };
        let raw_box = aobj
            .get("box")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 4);
        let crop_arr = aobj
            .get("source_crop")
            .and_then(|sc| {
                sc.as_array().filter(|a| a.len() == 4).or_else(|| {
                    sc.get("bounds")
                        .and_then(Value::as_array)
                        .filter(|a| a.len() == 4)
                })
            })
            .or(raw_box);
        let Some(ca) = crop_arr else { continue };
        let (Some(cx), Some(cy), Some(cwf), Some(chf)) = (
            ca[0].as_f64(),
            ca[1].as_f64(),
            ca[2].as_f64(),
            ca[3].as_f64(),
        ) else {
            continue;
        };
        if ![cx, cy, cwf, chf].iter().all(|v| v.is_finite()) || cwf <= 4.0 || chf <= 4.0 {
            continue;
        }
        let mut cx0 = (cx.floor().max(0.0) as u32).min(cw_u.saturating_sub(2));
        let mut cy0 = (cy.floor().max(0.0) as u32).min(ch_u.saturating_sub(2));
        let mut cw_crop = (cwf.ceil() as u32).min(cw_u - cx0).max(2);
        let mut ch_crop = (chf.ceil() as u32).min(ch_u - cy0).max(2);
        let area_frac = (f64::from(cw_crop) * f64::from(ch_crop)) / slide_area;
        if area_frac > 0.42 || (cw_crop >= cw_u && ch_crop >= ch_u) {
            continue;
        }

        // Reject pure-text labels mistakenly placed into `artwork`.
        let ocr_cov = ocr_coverage_fraction([cx0, cy0, cw_crop, ch_crop], &prep.ocr_lines);
        if (ocr_cov >= 0.65 && area_frac < 0.05) || (ocr_cov >= 0.85 && area_frac < 0.15) {
            continue;
        }

        let (mut bx, mut by, mut bw, mut bh) = if let Some(ba) = raw_box
            && let (Some(x), Some(y), Some(w), Some(h)) = (
                ba[0].as_f64(),
                ba[1].as_f64(),
                ba[2].as_f64(),
                ba[3].as_f64(),
            )
            && [x, y, w, h].iter().all(|v| v.is_finite())
            && w > 2.0
            && h > 2.0
        {
            let x = x.clamp(0.0, (cw - 2.0).max(0.0));
            let y = y.clamp(0.0, (ch - 2.0).max(0.0));
            (x, y, w.min(cw - x).max(2.0), h.min(ch - y).max(2.0))
        } else {
            (
                f64::from(cx0),
                f64::from(cy0),
                f64::from(cw_crop),
                f64::from(ch_crop),
            )
        };

        // Snap in-place pictorial crops to exact connected ink contours in raw-image mode.
        let in_place = (bx - f64::from(cx0)).abs() <= 6.0
            && (by - f64::from(cy0)).abs() <= 6.0
            && (bw - f64::from(cw_crop)).abs() <= 6.0
            && (bh - f64::from(ch_crop)).abs() <= 6.0;
        let allow_snap = aobj.get("snap").and_then(Value::as_bool) != Some(false);
        if allow_snap
            && in_place
            && let Some(ref_rgb) = ref_rgb_opt.as_ref()
        {
            let [sx, sy, sw, sh] = snap_artwork_crop_to_ink(
                ref_rgb,
                prep,
                [cx0, cy0, cw_crop, ch_crop],
                &clean_shapes,
                &text_boxes,
            );
            cx0 = sx;
            cy0 = sy;
            cw_crop = sw;
            ch_crop = sh;
            bx = f64::from(sx);
            by = f64::from(sy);
            bw = f64::from(sw);
            bh = f64::from(sh);
        }

        let mut exclude = Vec::new();
        for tb in &text_boxes {
            let ix0 = tb[0].max(cx0);
            let iy0 = tb[1].max(cy0);
            let ix1 = (tb[0] + tb[2]).min(cx0 + cw_crop);
            let iy1 = (tb[1] + tb[3]).min(cy0 + ch_crop);
            if ix1 > ix0 && iy1 > iy0 {
                exclude.push([ix0, iy0, ix1 - ix0, iy1 - iy0]);
            }
        }
        let mut exclude_quads = Vec::new();
        for q in &text_quads {
            let qx0 = q.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
            let qy0 = q.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
            let qx1 = q.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max);
            let qy1 = q.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
            if qx1 > f64::from(cx0)
                && qx0 < f64::from(cx0 + cw_crop)
                && qy1 > f64::from(cy0)
                && qy0 < f64::from(cy0 + ch_crop)
            {
                exclude_quads.push(*q);
            }
        }

        let base_id = aobj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("art{:02}", idx + 1));
        let mut id = base_id.clone();
        let mut sfx = 2u32;
        while !used_layer_ids.insert(id.clone()) {
            id = format!("{base_id}-{sfx}");
            sfx += 1;
        }
        let basis = aobj
            .get("basis")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("pictorial illustration or icon cropped from reference");

        let mut sc = json!({
            "bounds": [cx0, cy0, cw_crop, ch_crop],
            "exclude": exclude
        });
        if !exclude_quads.is_empty() {
            sc["exclude_quads"] = json!(exclude_quads);
        }
        let mut layer_obj = json!({
            "id": id,
            "image": { "path": ref_rel, "sha256": prep.ref_sha256 },
            "box": [bx.round(), by.round(), bw.round(), bh.round()],
            "basis": basis,
            "source_crop": sc
        });
        let mut synced = aobj.clone();
        synced.insert("id".into(), json!(id));
        synced.insert(
            "box".into(),
            json!([bx.round(), by.round(), bw.round(), bh.round()]),
        );
        synced.insert("source_crop".into(), json!([cx0, cy0, cw_crop, ch_crop]));
        if let Some(z) = aobj.get("z").and_then(Value::as_i64) {
            layer_obj["z"] = json!(z.clamp(-1000, 1000));
        }
        if let Some(vec_opt) = aobj.get("vectorize").filter(|v| !v.is_null()) {
            layer_obj["vectorize"] = vec_opt.clone();
        }
        synced_author_art.push(Value::Object(synced));
        clean_artwork.push(layer_obj);
    }
    if let Some(aobj) = author.as_object_mut() {
        aobj.insert("artwork".into(), Value::Array(synced_author_art));
    }

    let bg_rel = relative_from_dir(dir_rel, &prep.bg_path);
    let mut page_obj = json!({
        "id": prep.page_id,
        "background": { "path": bg_rel, "sha256": prep.bg_sha256 },
        "design": { "path": ref_rel, "sha256": prep.ref_sha256 },
        "copy": copy_map,
        "texts": clean_texts
    });
    if !clean_shapes.is_empty() {
        page_obj["native_shapes"] = Value::Array(clean_shapes);
    }
    if !clean_artwork.is_empty() {
        page_obj["artwork_layers"] = Value::Array(clean_artwork);
    }
    Ok(json!({
        "schema_version": 1,
        "canvas": {
            "width_px": prep.canvas.width_px,
            "height_px": prep.canvas.height_px,
            "width_in": prep.canvas.width_in,
            "height_in": prep.canvas.height_in
        },
        "styles": styles,
        "pages": [page_obj]
    }))
}

fn normalize_style(sobj: &Map<String, Value>) -> Value {
    let font = sobj
        .get("font")
        .and_then(Value::as_str)
        .map(normalize_font_name)
        .unwrap_or_else(|| "Noto Sans SC".into());
    let size_pt = sobj
        .get("size_pt")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(14.0)
        .clamp(6.0, 140.0);
    let color = sobj
        .get("color")
        .and_then(Value::as_str)
        .map(normalize_hex_color)
        .unwrap_or_else(|| "1A1A1A".into());
    let bold = sobj.get("bold").and_then(Value::as_bool).unwrap_or(false);
    let italic = sobj.get("italic").and_then(Value::as_bool).unwrap_or(false);
    let align = sobj
        .get("align")
        .and_then(Value::as_str)
        .filter(|a| matches!(*a, "left" | "center" | "right" | "justify"))
        .unwrap_or("left");
    let anchor = sobj
        .get("anchor")
        .and_then(Value::as_str)
        .filter(|a| matches!(*a, "top" | "middle" | "bottom"))
        .unwrap_or("middle");
    let wrap = sobj.get("wrap").and_then(Value::as_bool).unwrap_or(false);
    let line_spacing = sobj
        .get("line_spacing")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.4 && *v <= 4.0)
        .unwrap_or(1.12);
    json!({
        "font": font,
        "size_pt": size_pt,
        "color": color,
        "bold": bold,
        "italic": italic,
        "align": align,
        "anchor": anchor,
        "wrap": wrap,
        "margins_px": [0, 0, 0, 0],
        "line_spacing": line_spacing
    })
}

pub(crate) fn expand_repeated_shapes(raw_shapes: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(raw_shapes.len());
    for (shape_idx, sval) in raw_shapes.iter().enumerate() {
        let Some(sobj) = sval.as_object() else {
            continue;
        };
        let Some(robj) = sobj.get("repeat").and_then(Value::as_object) else {
            out.push(sval.clone());
            continue;
        };
        let Some(raw_box) = sobj
            .get("box")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 4)
        else {
            out.push(sval.clone());
            continue;
        };
        let (Some(x), Some(y), Some(w), Some(h)) = (
            raw_box[0].as_f64(),
            raw_box[1].as_f64(),
            raw_box[2].as_f64(),
            raw_box[3].as_f64(),
        ) else {
            out.push(sval.clone());
            continue;
        };
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
            continue;
        }
        let cols = robj
            .get("cols")
            .or_else(|| robj.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, MAX_REPEAT_INSTANCES as u64) as usize;
        let rows = robj
            .get("rows")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, MAX_REPEAT_INSTANCES as u64) as usize;
        let dx = robj
            .get("dx")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(w);
        let dy = robj
            .get("dy")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(h);
        let filled = robj
            .get("filled")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let per_item_colors = robj.get("colors").and_then(Value::as_array);
        let empty_border_color = robj
            .get("empty_border_color")
            .or_else(|| robj.get("empty_stroke"))
            .and_then(Value::as_str);
        let empty_border_pt = robj
            .get("empty_border_pt")
            .or_else(|| robj.get("empty_stroke_pt"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        let empty_color = robj
            .get("empty_color")
            .or_else(|| robj.get("empty_fill"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                if empty_border_color.is_some_and(|c| {
                    let l = c.trim().to_ascii_lowercase();
                    !l.is_empty() && l != "none" && l != "transparent"
                }) {
                    "none"
                } else {
                    "E5E0D8"
                }
            });

        let base_id = sobj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("sh{:02}", shape_idx + 1));

        let mut base = sobj.clone();
        base.remove("repeat");

        let mut emitted = 0usize;
        for r in 0..rows {
            for c in 0..cols {
                if emitted >= MAX_REPEAT_INSTANCES {
                    break;
                }
                let mut inst = base.clone();
                let id = if rows == 1 {
                    format!("{base_id}_{c}")
                } else {
                    format!("{base_id}_r{r}_c{c}")
                };
                inst.insert("id".into(), json!(id));
                inst.insert(
                    "box".into(),
                    json!([x + (c as f64) * dx, y + (r as f64) * dy, w, h]),
                );
                if let Some(col) = per_item_colors
                    .and_then(|arr| arr.get(emitted))
                    .and_then(Value::as_str)
                {
                    inst.remove("fill");
                    inst.insert("color".into(), json!(col));
                } else if filled.is_some_and(|f| emitted >= f) {
                    inst.remove("fill");
                    inst.insert("color".into(), json!(empty_color));
                    if let Some(ebc) = empty_border_color {
                        inst.remove("stroke");
                        inst.insert("border_color".into(), json!(ebc));
                    }
                    if let Some(ebpt) = empty_border_pt {
                        inst.remove("stroke_pt");
                        inst.insert("border_pt".into(), json!(ebpt));
                    }
                }
                out.push(Value::Object(inst));
                emitted += 1;
            }
            if emitted >= MAX_REPEAT_INSTANCES {
                break;
            }
        }
    }
    out
}

pub(crate) fn normalize_shape_preset(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rect" | "rectangle" | "box" | "bar" => "rect",
        "roundrect" | "round_rect" | "roundedrect" | "rounded_rect" | "card" | "pill" => {
            "roundRect"
        }
        "round1rect" => "round1Rect",
        "round2samerect" => "round2SameRect",
        "snip1rect" => "snip1Rect",
        "ellipse" | "circle" | "oval" => "ellipse",
        "rightarrow" | "right_arrow" | "arrow" => "rightArrow",
        "leftarrow" | "left_arrow" => "leftArrow",
        "downarrow" | "down_arrow" => "downArrow",
        "uparrow" | "up_arrow" => "upArrow",
        "triangle" => "triangle",
        "chevron" => "chevron",
        "line" | "divider" => "line",
        "straightconnector1" => "straightConnector1",
        "bentconnector3" => "bentConnector3",
        "curvedconnector3" => "curvedConnector3",
        "donut" | "ring" => "donut",
        "diamond" => "diamond",
        "parallelogram" => "parallelogram",
        "trapezoid" => "trapezoid",
        "hexagon" => "hexagon",
        "octagon" => "octagon",
        "star5" => "star5",
        "cloud" => "cloud",
        "wedgerectcallout" => "wedgeRectCallout",
        _ => "roundRect",
    }
}

pub(crate) fn normalize_font_name(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return "Noto Sans SC".into();
    }
    let l = t.to_ascii_lowercase();
    if l.contains("pingfang")
        || l.contains("yahei")
        || l.contains("simhei")
        || l.contains("heiti")
        || l.contains("source han sans")
        || l.contains("noto sans cjk")
        || l == "sans-serif"
    {
        "Noto Sans SC".into()
    } else {
        t.to_string()
    }
}

pub(crate) fn normalize_hex_color(raw: &str) -> String {
    let hex: String = raw
        .trim()
        .trim_start_matches('#')
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(6)
        .collect();
    if hex.len() == 6 {
        hex.to_ascii_uppercase()
    } else {
        "1A1A1A".into()
    }
}

fn run_deterministic_qa(prep: &DirectPagePrep, spec: &Value, inspect: &Value) -> Value {
    let cw = prep.canvas.width_px;
    let ch = prep.canvas.height_px;
    let page = &spec["pages"][0];
    let texts = page["texts"].as_array().cloned().unwrap_or_default();
    let shapes = page["native_shapes"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let mut hard_issues: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();

    // 1. Check font fallbacks & missing glyphs from DeckCraft inspection.
    if let Some(fs) = inspect.get("font_summary") {
        let missing = fs["missing_glyph_runs"].as_u64().unwrap_or(0);
        let fallback = fs["fallback_runs"].as_u64().unwrap_or(0);
        if missing > 0 {
            hard_issues.push(json!({ "code": "MISSING_GLYPHS", "count": missing }));
        }
        if fallback > 0 {
            warnings.push(json!({ "code": "FONT_FALLBACK", "count": fallback }));
        }
    }

    // 2. Check severe text-text overlaps, off-canvas bounds, and single-line width overflow.
    let pt_per_px = (prep.canvas.height_in * 72.0) / ch.max(1.0);
    let styles_map = spec["styles"].as_object();
    let mut boxes: Vec<(&str, [f64; 4])> = Vec::new();
    for t in &texts {
        let id = t["id"].as_str().unwrap_or("?");
        let Some(a) = t["box"].as_array().filter(|a| a.len() == 4) else {
            continue;
        };
        let b = [
            a[0].as_f64().unwrap_or(0.0),
            a[1].as_f64().unwrap_or(0.0),
            a[2].as_f64().unwrap_or(0.0),
            a[3].as_f64().unwrap_or(0.0),
        ];
        if b[0] < -1.0 || b[1] < -1.0 || b[0] + b[2] > cw + 1.0 || b[1] + b[3] > ch + 1.0 {
            hard_issues.push(json!({ "code": "OFF_CANVAS", "id": id, "box": b }));
        }
        // Estimate single-line rendered width to catch right-edge clipping.
        let sref = t["style"]
            .as_str()
            .and_then(|sn| styles_map.and_then(|m| m.get(sn)));
        let wrap = t["format"]["wrap"]
            .as_bool()
            .or_else(|| sref.and_then(|s| s["wrap"].as_bool()))
            .unwrap_or(false);
        let size_pt = t["format"]["size_pt"]
            .as_f64()
            .or_else(|| sref.and_then(|s| s["size_pt"].as_f64()))
            .unwrap_or(14.0);
        let bold = t["format"]["bold"]
            .as_bool()
            .or_else(|| sref.and_then(|s| s["bold"].as_bool()))
            .unwrap_or(false);
        if !wrap
            && let Some(txt) = t["text"].as_str()
            && !txt.contains('\n')
        {
            let est_w =
                estimate_em_chars(txt) * (size_pt / pt_per_px) * if bold { 1.06 } else { 1.0 };
            if b[0] + est_w > cw - 6.0 {
                let target_pt = ((cw - 24.0 - b[0]).max(40.0) / estimate_em_chars(txt).max(1.0)
                    * pt_per_px
                    / if bold { 1.06 } else { 1.0 }
                    * 10.0)
                    .floor()
                    / 10.0;
                hard_issues.push(json!({
                    "code": "TEXT_RIGHT_EDGE_CLIP",
                    "id": id,
                    "est_right_px": (b[0] + est_w).round(),
                    "canvas_w": cw,
                    "fix": format!("Shift `{id}` x left or reduce size_pt <= {target_pt} so text fits inside canvas width {cw}")
                }));
            } else if est_w > b[2] * 1.15 && est_w - b[2] > 28.0 {
                warnings.push(json!({
                    "code": "TEXT_BOX_NARROW",
                    "id": id,
                    "box_w": b[2].round(),
                    "est_w": est_w.round()
                }));
            }
        }
        boxes.push((id, b));
    }
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let (id1, a) = boxes[i];
            let (id2, b) = boxes[j];
            let ix = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
            let iy = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
            if ix > 0.0 && iy > 0.0 {
                let inter = ix * iy;
                let min_a = (a[2] * a[3]).min(b[2] * b[3]).max(1.0);
                if inter / min_a > 0.30 {
                    hard_issues.push(json!({
                        "code": "TEXT_OVERLAP",
                        "ids": [id1, id2],
                        "overlap_pct": ((inter / min_a) * 100.0).round()
                    }));
                }
            }
        }
    }

    // 3. Check text colliding with thin vertical accent bars OR connectors/arrows.
    for s in &shapes {
        let Some(a) = s["box"].as_array().filter(|a| a.len() == 4) else {
            continue;
        };
        let sb = [
            a[0].as_f64().unwrap_or(0.0),
            a[1].as_f64().unwrap_or(0.0),
            a[2].as_f64().unwrap_or(0.0),
            a[3].as_f64().unwrap_or(0.0),
        ];
        let sid = s["id"].as_str().unwrap_or("shape");
        if sb[2] <= 28.0 && sb[3] >= 40.0 {
            for &(tid, tb) in &boxes {
                let ix = (sb[0] + sb[2]).min(tb[0] + tb[2]) - sb[0].max(tb[0]);
                let iy = (sb[1] + sb[3]).min(tb[1] + tb[3]) - sb[1].max(tb[1]);
                if ix > 2.0 && iy > 8.0 {
                    hard_issues.push(json!({
                        "code": "TEXT_HITS_ACCENT_BAR",
                        "text_id": tid,
                        "shape_id": sid,
                        "fix": format!("Shift `{tid}` x >= {}", (sb[0] + sb[2] + 12.0).round())
                    }));
                }
            }
        }
        let is_connector = s.get("path").is_some()
            || matches!(
                s["preset"].as_str(),
                Some("line" | "straightConnector1" | "bentConnector3" | "curvedConnector3")
            )
            || (s["color"].as_str() == Some("none")
                && !matches!(
                    s["preset"].as_str(),
                    Some("ellipse" | "donut" | "diamond" | "triangle" | "star5")
                )
                && sb[2].min(sb[3]) <= 45.0);
        if is_connector {
            for &(tid, tb) in &boxes {
                let ix = (sb[0] + sb[2]).min(tb[0] + tb[2] - 4.0) - sb[0].max(tb[0] + 4.0);
                let iy = (sb[1] + sb[3]).min(tb[1] + tb[3] - 4.0) - sb[1].max(tb[1] + 4.0);
                if (ix > 14.0 && iy > 3.0) || (iy > 14.0 && ix > 3.0) {
                    hard_issues.push(json!({
                        "code": "CONNECTOR_HITS_TEXT",
                        "shape_id": sid,
                        "text_id": tid,
                        "shape_box": sb,
                        "text_box": tb,
                        "fix": format!("Move connector `{sid}` box outside `{tid}` (remember `box` is [left_x, top_y, width, height]!)")
                    }));
                }
            }
        }
        // Check card/pill/banner edges slicing horizontally across text boxes.
        if !is_connector && sb[2] >= 100.0 && sb[3] >= 28.0 {
            let sy0 = sb[1];
            let sy1 = sb[1] + sb[3];
            for &(tid, tb) in &boxes {
                let ix = (sb[0] + sb[2]).min(tb[0] + tb[2]) - sb[0].max(tb[0]);
                if ix < 24.0 {
                    continue;
                }
                let ty0 = tb[1];
                let ty1 = tb[1] + tb[3];
                if sy0 > ty0 + 5.0 && sy0 < ty1 - 5.0 {
                    hard_issues.push(json!({
                        "code": "SHAPE_EDGE_CUTS_TEXT",
                        "shape_id": sid,
                        "text_id": tid,
                        "edge": "top",
                        "fix": format!("Move `{sid}` top y <= {} (and increase h) so it encloses `{tid}` cleanly", (ty0 - 10.0).max(0.0).round())
                    }));
                } else if sy1 > ty0 + 5.0 && sy1 < ty1 - 5.0 {
                    hard_issues.push(json!({
                        "code": "SHAPE_EDGE_CUTS_TEXT",
                        "shape_id": sid,
                        "text_id": tid,
                        "edge": "bottom",
                        "fix": format!("Increase `{sid}` h so bottom y >= {} encloses `{tid}` cleanly", (ty1 + 10.0).round())
                    }));
                }
            }
        }
    }

    // 4. Check OCR text coverage (compact normalized substring check).
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '•' | '·' | '-' | '—'))
            .flat_map(char::to_lowercase)
            .collect()
    };
    let all_norm: String = texts
        .iter()
        .filter_map(|t| t["text"].as_str())
        .map(norm)
        .collect::<Vec<_>>()
        .join("|");
    let mut missing_ocr = Vec::new();
    for line in &prep.ocr_lines {
        let nl = norm(&line.text);
        if nl.chars().count() >= 2 && !all_norm.contains(&nl) {
            missing_ocr.push(line.text.clone());
        }
    }
    if !missing_ocr.is_empty() {
        warnings.push(json!({ "code": "OCR_LINES_UNMATCHED", "lines": missing_ocr }));
    }

    json!({
        "text_count": texts.len(),
        "shape_count": shapes.len(),
        "artwork_count": page["artwork_layers"].as_array().map(Vec::len).unwrap_or(0),
        "hard_issues": hard_issues,
        "warnings": warnings
    })
}

fn build_direct_prompt(
    workspace: &Path,
    prep: &DirectPagePrep,
    state: &DirectPageState,
    phase: &str,
    shared_brief: &str,
) -> (Vec<String>, String) {
    let mut attachments = vec![prep.ref_ruler.clone()];
    let ccol = prep.canvas_color.as_deref().unwrap_or("F8F6F1");

    let image_legend = if phase == "build" {
        if let Some(bg) = &prep.bg_preview {
            attachments.push(bg.clone());
            "Images: (1) reference slide with bold canvas-pixel coordinate ruler along top/left edges (200px major / 100px minor grid), (2) blank artwork background."
        } else {
            "Image: (1) reference slide with bold canvas-pixel coordinate ruler along top/left edges (200px major / 100px minor grid). Read exact [x,y,w,h] directly off the ruler!"
        }
    } else {
        if let Some(r) = &state.last_render_jpg {
            attachments.push(r.clone());
        }
        if let Some(b) = &state.last_blank_jpg {
            attachments.push(b.clone());
            "Images: (1) target reference slide with pixel ruler, (2) your rendered editable PPTX slide WITH THE SAME PIXEL RULER (read exact coordinate deltas directly!), (3) text-stripped anti-cheat render (must show ZERO readable text and clean native cards/shapes + seamless artwork)."
        } else {
            "Images: (1) target reference slide with pixel ruler, (2) your rendered editable PPTX slide WITH THE SAME PIXEL RULER."
        }
    };

    let has_seeded_ocr = !prep.ocr_lines.is_empty();
    let mut prompt = if phase == "build" {
        let mode_note = if prep.is_raw_image {
            format!(
                "- RAW-IMAGE MODE: base canvas is solid `#{ccol}` (`clean-canvas.png`). Reconstruct ALL cards, headers, pills, dividers, accent bars, arrows, and connectors as editable `shapes`; put genuine pictorial illustrations, 3D graphics, diagrams, and bullet icons in `artwork` (cropped cleanly from the reference; overlapping OCR text + rotated quads are auto-inpainted seamlessly and uniform outer backdrop becomes transparent!).\n\
                - CRITICAL: NEVER put pure text labels or whole text cards into `artwork`! Cards/headers/bars/dividers/connectors belong in `shapes`. Only pictorial graphics, 3D illustrations, flywheels + funnels, sunbursts, scales, brains, and small icons belong in `artwork` (max 40% slide area each).\n\
                - Z-ORDER: container `shapes` automatically paint BEHIND `artwork`, while smaller overlay shapes sitting over larger artwork paint ABOVE; set explicit `z` (`-20..20`) whenever needed.\n"
            )
        } else {
            "- PAIRED BACKGROUND MODE: blank artwork background is already supplied; focus on exact native `texts` (plus any optional `shapes` if needed).\n".into()
        };
        let text_schema_note = if has_seeded_ocr {
            "- PRE-LOADED OCR TEXTS: `t01..tN` listed below are ALREADY loaded onto the canvas at their exact measured OCR coordinates, colors, font sizes, and tilt `rotation`! Do NOT re-emit unchanged text boxes. Instead emit ONLY `upsert_texts` (and optional `remove_texts`) to: (a) fix OCR typos (e.g. `Saas`->`SaaS`, `Agentos`->`AgentOS`), (b) set `bold:true`/`italic:true`/`align:\"center\"` where visually needed, (c) upgrade mixed-color lines to inline `runs` (keeping exact OCR `box` & `size_pt` so nothing clips off the right edge!), or (d) add any line OCR missed.\n"
        } else {
            "- Text: emit full `texts` array; keep every title/subtitle/label/bullet verbatim, `wrap:false` for single lines, `runs` for mixed-color lines, `font:\"Noto Sans SC\"`.\n"
        };
        let schema_block = if has_seeded_ocr {
            "Schema (return ONE compact minified JSON object):\n\
            {\n\
              \"upsert_texts\": [\n\
                {\"id\":\"t01\",\"bold\":true},\n\
                {\"id\":\"t18\",\"bold\":true,\"runs\":[{\"text\":\"AAIF\",\"color\":\"C49732\"},{\"text\":\" body \",\"color\":\"1A1A1A\"},{\"text\":\"OAOSF\",\"color\":\"C49732\"}]}\n\
              ],\n\
              \"remove_texts\": [],\n\
              \"shapes\": [\n\
                {\"id\":\"sh01\",\"preset\":\"roundRect\",\"box\":[x,y,w,h],\"color\":\"FFFFFF\",\"border_color\":\"C9A227\",\"border_pt\":1.5,\"corner_radius_pt\":8,\"z\":-10},\n\
                {\"id\":\"conn01\",\"box\":[x,y,w,h],\"color\":\"none\",\"border_color\":\"C9A227\",\"border_pt\":1.5,\"path\":\"M 0 0 L 80 0 L 120 40\",\"dash\":\"solid\",\"tail_end\":\"triangle\"}\n\
              ],\n\
              \"artwork\": [\n\
                {\"id\":\"art01\",\"box\":[x,y,w,h],\"source_crop\":[x,y,w,h],\"basis\":\"complete central illustration including funnels/icons/curved rim caption\"}\n\
              ]\n\
            }\n"
        } else {
            "Schema (return ONE compact minified JSON object):\n\
            {\n\
              \"texts\": [\n\
                {\"id\":\"t01\",\"text\":\"...\",\"box\":[x,y,w,h],\"size_pt\":28,\"color\":\"1A1A1A\",\"bold\":true,\"italic\":false,\"align\":\"left\",\"wrap\":false,\"rotation\":0}\n\
              ],\n\
              \"shapes\": [...],\n\
              \"artwork\": [...]\n\
            }\n"
        };
        format!(
            "Task: Build page `{}` as a pixel-faithful, genuinely editable 16:9 PowerPoint slide.\n\
            {image_legend}\n\
            Canvas: `width_px={}`, `height_px={}`, `width_in={:.4}`, `height_in={:.4}`. Every `box` is `[left_x, top_y, width, height]` in canvas pixels (NOT `[x1, y1, x2, y2]` and NOT `[right_x, ...]`).\n\
            {mode_note}\
            {text_schema_note}\
            {schema_block}\
            Key rules:\n\
            - Shapes: presets include `rect`, `roundRect`, `ellipse`, `rightArrow`, `leftArrow`, `upArrow`, `downArrow`, `triangle`, `chevron`, `donut`, `diamond`, `line`; or use `path` (`M x y L x y C ... Z` in local `[0..w,0..h]`) with `color:\"none\"` for connectors, bent wires, arcs, and brackets! Use `preset:\"rect\"` for sharp-cornered dark banners, vertical accent bars, and divider lines. For right-side connectors pointing left into a center diagram, set `left_x` to the LEFT endpoint (at the diagram) and draw `M w 0 L 0 0` so the connector sits BETWEEN the card and diagram without crossing card text!\n\
            - Repeated micro-shapes (dot/rating matrices, tiled indicators, grid cells): NEVER emit >30 individual repetitive shapes! Use ONE shape with `\"repeat\":{{\"cols\":5,\"rows\":1,\"dx\":20,\"dy\":0,\"filled\":4,\"empty_color\":\"none\",\"empty_border_color\":\"9E978E\"}}` (or optional `\"colors\":[...]`) and pure Rust expands it into crisp editable vectors.\n\
            - Artwork: measure the COMPLETE outer bounds of each illustration/diagram/funnel/spokes/icons from the ruler (leave ~12px margin around ALL outer elements such as funnels, bottom icons, and curved arc text so NOTHING is clipped!). Include small bullet icons as individual `artwork` crops if present.\n",
            prep.page_id,
            prep.canvas.width_px,
            prep.canvas.height_px,
            prep.canvas.width_in,
            prep.canvas.height_in,
        )
    } else {
        format!(
            "Task: Self-review and polish page `{}` ({phase}).\n\
            {image_legend}\n\
            Canvas: `width_px={}`, `height_px={}`.\n\
            Compare Image (2) and Image (3) directly against Image (1) reference:\n\
            1. Check ALL text: exact wording/punctuation/numbers, multi-color `runs`, bold/italic, tilted `rotation` on 3D faces, font size, alignment, and ZERO overlap with vertical accent bars, icons, or card borders.\n\
            2. Check ALL shapes against the 200px ruler gridlines on Image (1) vs Image (2): exact card widths/heights/edges (cards must NOT cross center dividers or sit >25px off reference positions!), rounded vs square corners, header bars, divider lines, vertical accent bars (e.g. gold left stripe on dark banners), arrows, and connectors (NEVER crossing text!).\n\
            3. Check ALL artwork & icons in BOTH Image (2) and Image (3): NOTHING clipped/chopped at crop edges (e.g. flywheel tops, all 4 funnels, spokes, icons, curved rim text), NO leaked card-border fragments inside artwork crops, NO missing bullet icons, and ZERO readable text left in Image (3).\n\
            4. Fix ALL deterministic QA `hard_issues` and real `warnings` below.\n\
            - Keep reasoning to at most 3 short bullets; do NOT re-check every coordinate one by one. If the slide is visually faithful and has zero `hard_issues`, immediately reply ONLY `{{\"done\":true}}`.\n\
            - Otherwise reply ONLY ONE compact JSON delta patch fixing ALL remaining issues at once:\n\
              {{\"upsert_texts\":[...],\"remove_texts\":[...],\"upsert_shapes\":[...],\"remove_shapes\":[...],\"upsert_artwork\":[...],\"remove_artwork\":[...]}}\n\
              (Items merge by `id` — include only changed fields on existing IDs, or full fields for new IDs.)\n",
            prep.page_id, prep.canvas.width_px, prep.canvas.height_px,
        )
    };

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Instructions]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }

    if prep
        .inputs_excerpt
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        prompt.push_str("\n[Authoritative Copy / Page Inputs]\n");
        prompt.push_str(&serde_json::to_string(&prep.inputs_excerpt).unwrap_or_default());
        prompt.push('\n');
    }

    if phase == "build" {
        if has_seeded_ocr {
            let seeded = seed_ocr_author(prep);
            prompt.push_str("\n[Pre-loaded OCR Texts (t01..tN — ALREADY placed on canvas at exact OCR coordinates; only send upsert_texts/remove_texts for edits!)]\n");
            prompt.push_str(&serde_json::to_string(&seeded["texts"]).unwrap_or_default());
            prompt.push('\n');
        }
    } else {
        if let Some(qa) = &state.last_qa {
            prompt.push_str("\n[Deterministic QA Report]\n");
            prompt.push_str(&serde_json::to_string(qa).unwrap_or_default());
            prompt.push('\n');
        }
        if let Some(ap) = &state.last_author_path
            && let Ok(raw) = fs::read_to_string(workspace.join(ap))
        {
            prompt.push_str("\n[Your Current Slide JSON]\n");
            prompt.push_str(&raw);
            prompt.push('\n');
        }
    }

    if let Some(err) = &state.last_error {
        prompt.push_str("\n[Previous Build/Parse Error — fix completely]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }

    (attachments, prompt)
}

/// Finalize a `direct` workflow: merge all per-page DeckCraft specs in exact
/// requested order into one unified multi-slide `.pptx` deliverable + previews.
pub fn finalize_direct(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    page_ids: &[String],
    deliverable: &str,
) -> Result<Value> {
    let mut merged_styles = Map::new();
    let mut merged_pages = Vec::with_capacity(page_ids.len());
    let mut canvas: Option<Value> = None;

    let combined_dir_rel = format!(".octos/direct/{short_id}/assembled");
    fs::create_dir_all(workspace.join(&combined_dir_rel))?;

    for pid in page_ids {
        let state = load_state(workspace, short_id, pid);
        let spec_rel = state
            .last_spec_path
            .ok_or_else(|| eyre!("page `{pid}` has no built spec to assemble"))?;
        let spec_full = workspace.join(&spec_rel);
        let spec_dir = spec_full
            .parent()
            .ok_or_else(|| eyre!("spec path missing parent"))?;
        let spec: Value = serde_json::from_slice(&fs::read(&spec_full)?)?;

        if canvas.is_none() {
            canvas = Some(spec["canvas"].clone());
        }
        if let Some(smap) = spec["styles"].as_object() {
            for (k, v) in smap {
                merged_styles.insert(format!("{pid}__{k}"), v.clone());
            }
        }
        let mut page = spec["pages"][0].clone();
        // Rewrite relative asset paths from page dir -> workspace-relative -> combined dir.
        if let Some(bg) = page.get_mut("background") {
            rewrite_asset_rel(workspace, spec_dir, &combined_dir_rel, bg);
        }
        if let Some(design) = page.get_mut("design") {
            rewrite_asset_rel(workspace, spec_dir, &combined_dir_rel, design);
        }
        if let Some(layers) = page.get_mut("artwork_layers").and_then(Value::as_array_mut) {
            for l in layers {
                if let Some(img) = l.get_mut("image") {
                    rewrite_asset_rel(workspace, spec_dir, &combined_dir_rel, img);
                }
            }
        }
        if let Some(texts) = page.get_mut("texts").and_then(Value::as_array_mut) {
            for t in texts {
                if let Some(sn) = t.get("style").and_then(Value::as_str).map(str::to_string) {
                    t["style"] = json!(format!("{pid}__{sn}"));
                }
            }
        }
        merged_pages.push(page);
    }

    let combined_spec = json!({
        "schema_version": 1,
        "canvas": canvas.ok_or_else(|| eyre!("no pages to assemble"))?,
        "styles": merged_styles,
        "pages": merged_pages
    });
    let combined_spec_rel = format!("{combined_dir_rel}/combined-spec.json");
    fs::write(
        workspace.join(&combined_spec_rel),
        serde_json::to_vec_pretty(&combined_spec)?,
    )?;

    let build_out_rel = format!("{combined_dir_rel}/deck-build");
    let build_out_abs = workspace.join(&build_out_rel);
    if build_out_abs.exists() {
        let _ = fs::remove_dir_all(&build_out_abs);
    }
    let built = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "build",
            "spec": combined_spec_rel,
            "output": build_out_rel
        }),
        Some(coordinator),
    )?;
    if built["tool_success"] == false {
        bail!("final DeckCraft assembly failed: {built}");
    }

    let src_pptx = workspace.join(format!("{build_out_rel}/editable.pptx"));
    let dest_pptx = workspace.join(deliverable);
    if let Some(parent) = dest_pptx.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(&src_pptx, &dest_pptx)
        .wrap_err_with(|| format!("copy final PPTX to `{deliverable}`"))?;

    let render_dir = final_render_dir(deliverable);
    let _ = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "render",
            "input": deliverable,
            "output": render_dir,
            "width": PREVIEW_WIDTH
        }),
        Some(coordinator),
    )?;
    let inspect = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "inspect", "input": deliverable }),
        Some(coordinator),
    )
    .unwrap_or(Value::Null);
    let rendered_slides: Vec<String> = (1..=page_ids.len())
        .map(|i| format!("{render_dir}/slide-{i:03}.png"))
        .collect();

    Ok(json!({
        "status": "assembled",
        "mode": "direct",
        "deliverable": deliverable,
        "slide_count": page_ids.len(),
        "render_dir": render_dir,
        "rendered_slides": rendered_slides,
        "font_summary": inspect["font_summary"]
    }))
}

fn rewrite_asset_rel(workspace: &Path, from_dir: &Path, to_dir_rel: &str, asset: &mut Value) {
    let Some(path_str) = asset.get("path").and_then(Value::as_str) else {
        return;
    };
    let joined = from_dir.join(path_str);
    if let Ok(canon) = joined.canonicalize()
        && let Ok(ws_canon) = workspace.canonicalize()
        && let Ok(rel) = canon.strip_prefix(&ws_canon)
    {
        asset["path"] = json!(relative_from_dir(to_dir_rel, &rel.to_string_lossy()));
    }
}

fn final_render_dir(deliverable: &str) -> String {
    let stem = Path::new(deliverable)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("deck");
    match Path::new(deliverable).parent() {
        Some(p) if !p.as_os_str().is_empty() => format!("{}/{stem}-rendered", p.to_string_lossy()),
        _ => format!("{stem}-rendered"),
    }
}

fn relative_from_dir(dir_rel: &str, workspace_rel: &str) -> String {
    let depth = Path::new(dir_rel)
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    let mut prefix = String::new();
    for _ in 0..depth {
        prefix.push_str("../");
    }
    format!("{prefix}{workspace_rel}")
}

pub(crate) fn extract_json_object(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed)
        && v.is_object()
    {
        return Ok(v);
    }
    // Strip markdown code fences if model wrapped JSON.
    for fence in ["```json", "```"] {
        if let Some(start) = trimmed.find(fence) {
            let after = &trimmed[start + fence.len()..];
            if let Some(end) = after.rfind("```") {
                let inner = after[..end].trim();
                if let Ok(v) = serde_json::from_str::<Value>(inner)
                    && v.is_object()
                {
                    return Ok(v);
                }
            }
        }
    }
    // Find balanced outer `{ ... }`.
    let bytes = trimmed.as_bytes();
    let Some(first) = bytes.iter().position(|&b| b == b'{') else {
        bail!("worker reply did not contain a JSON object");
    };
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (idx, &b) in bytes.iter().enumerate().skip(first) {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    let slice = &trimmed[first..=idx];
                    if let Ok(v) = serde_json::from_str::<Value>(slice)
                        && v.is_object()
                    {
                        return Ok(v);
                    }
                    break;
                }
            }
            _ => {}
        }
    }
    bail!("could not parse valid JSON object from worker reply")
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_repeated_shapes_handles_dot_strips_2d_grids_and_colors() {
        let shapes = vec![
            json!({
                "id": "rating",
                "preset": "ellipse",
                "box": [100, 200, 12, 12],
                "color": "2D5A7B",
                "repeat": {
                    "cols": 5,
                    "dx": 18,
                    "filled": 3,
                    "empty_border_color": "9E978E",
                    "empty_border_pt": 1.25
                }
            }),
            json!({
                "id": "grid",
                "preset": "rect",
                "box": [10, 20, 8, 8],
                "color": "111111",
                "repeat": {
                    "rows": 2,
                    "cols": 2,
                    "dx": 12,
                    "dy": 14,
                    "colors": ["AA0000", "00AA00", "0000AA", "AAAAAA"]
                }
            }),
            json!({
                "id": "plain",
                "preset": "rect",
                "box": [0, 0, 50, 10],
                "color": "333333"
            }),
        ];

        let expanded = expand_repeated_shapes(&shapes);
        assert_eq!(expanded.len(), 5 + 4 + 1);

        // First 3 dots filled, last 2 hollow with empty_border_color.
        assert_eq!(expanded[0]["id"], "rating_0");
        assert_eq!(expanded[0]["box"], json!([100.0, 200.0, 12.0, 12.0]));
        assert_eq!(expanded[0]["color"], "2D5A7B");
        assert!(expanded[0].get("repeat").is_none());

        assert_eq!(expanded[2]["id"], "rating_2");
        assert_eq!(expanded[2]["box"], json!([136.0, 200.0, 12.0, 12.0]));
        assert_eq!(expanded[2]["color"], "2D5A7B");

        assert_eq!(expanded[3]["id"], "rating_3");
        assert_eq!(expanded[3]["box"], json!([154.0, 200.0, 12.0, 12.0]));
        assert_eq!(expanded[3]["color"], "none");
        assert_eq!(expanded[3]["border_color"], "9E978E");
        assert_eq!(expanded[3]["border_pt"], 1.25);

        // 2x2 grid with per-item colors.
        assert_eq!(expanded[5]["id"], "grid_r0_c0");
        assert_eq!(expanded[5]["color"], "AA0000");
        assert_eq!(expanded[8]["id"], "grid_r1_c1");
        assert_eq!(expanded[8]["box"], json!([22.0, 34.0, 8.0, 8.0]));
        assert_eq!(expanded[8]["color"], "AAAAAA");

        // Plain shape untouched.
        assert_eq!(expanded[9]["id"], "plain");
    }

    #[test]
    fn expand_repeated_shapes_caps_instance_count() {
        let shapes = vec![json!({
            "id": "huge",
            "preset": "ellipse",
            "box": [0, 0, 4, 4],
            "color": "111111",
            "repeat": { "rows": 50, "cols": 50, "dx": 5, "dy": 5 }
        })];
        let expanded = expand_repeated_shapes(&shapes);
        assert_eq!(expanded.len(), MAX_REPEAT_INSTANCES);
    }
}
