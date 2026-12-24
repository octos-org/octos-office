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
const JPEG_QUALITY: u8 = 86;
const MAX_BUILD_ROUNDS: u32 = 4;
const MAX_ATTEMPTS: u32 = 12;
const MAX_INLINE_INPUT_BYTES: usize = 48 * 1024;
const MAX_ERROR_CHARS: usize = 2000;
const MAX_NEXT_JOBS_BYTES: usize = 180_000;
const MAX_REPEAT_INSTANCES: usize = 256;

const DIRECT_SYSTEM_PROMPT: &str = "\
You are a presentation engineer reconstructing a 16:9 slide into genuinely editable PowerPoint primitives on the pure-Rust DeckCraft engine.\n\
Goal: faithfully match the reference slide's layout, chart geometry and proportions, typography, color contrast, and illustrations while keeping every text element, chart mark, card, and divider natively editable.\n\
Pacing: round coordinates to the nearest 5px and keep internal planning concise (do not agonize over 1px decimals or re-verify every unchanged box) so the complete JSON response finishes well inside the token budget. Output only one valid JSON object with no markdown fences.\n\
Available primitives: inline multi-color text `runs`, rotated labels, DrawingML shapes (`rect`, `roundRect`, `ellipse`, arrows, `line`, custom Bézier `path`), `z`-order, compact `repeat` arrays for dot/rating matrices or grids (prefer `repeat` over emitting >30 individual micro-shapes), and auto-inpainted transparent `artwork` crops for pictorial illustrations and icons.\n\
Completion criteria: your finished slide is verified by an objective pixel diff and an independent visual judge checking chart/bar proportions, text and numeric completeness, legibility contrast, clean text/shape separation, and unclipped artwork.\n\
If a renderer, font, QA false-positive, or schema limitation in the harness itself prevents matching the reference, include an optional `\"harness_issue\": \"...\"` string explaining what blocked you.";

const JUDGE_SYSTEM_PROMPT: &str = "\
You are an independent visual auditor verifying a reconstructed editable PowerPoint slide against its original reference image.\n\
Compare the rendered PPTX slide, the red-highlighted pixel-diff overlay, and the text-stripped anti-cheat render against the reference slide.\n\
Pacing: keep internal reasoning brief and decisive — focus on material visual discrepancies highlighted by the diff overlay and QA report rather than 1-3px font kerning differences. Output only one compact JSON object with no markdown fences.\n\
Completion criteria:\n\
1. Chart & geometry fidelity: every bar, diverging bar, progress bar, dot strip, trend line, card, pill badge, and divider matches the reference position, direction, length, and color.\n\
2. Text & numeric completeness: every title, subtitle, axis label, footnote, and number (including standalone single digits beside dot strips or bars) is present, accurate, unclipped, and legible with high contrast against its background/bar fill. Do not fail an otherwise accurate slide solely because the bundled Noto Sans SC Bold font renders slightly lighter or with minor kerning differences compared to an ultra-black raster display font — record engine/font/QA limitations in optional `harness_issue` instead.\n\
3. Clean separation: no bar, line, legend swatch, stray block, or card edge cuts across or covers text.\n\
4. Artwork & editability: pictorial illustrations and icons are intact and unclipped, and the text-stripped render (Image 4) shows no residual text.\n\
Output schema:\n\
{\"pass\":true,\"score\":95,\"defects\":[],\"harness_issue\":\"\"}\n\
Set `pass: true` when score meets the threshold and no material visual discrepancy remains. Omit `harness_issue` (or leave it empty) unless a harness, font, renderer, or QA false-positive limitation itself caused a discrepancy. When `pass: false`, list concrete coordinate-anchored defects (`[x,y,w,h] ...`) so the builder can fix every issue in one repair pass.";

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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectStage {
    #[default]
    Build,
    Judge,
    Repair,
    Done,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct DirectPageState {
    pub turn: u32,
    pub attempts: u32,
    pub done: bool,
    #[serde(default)]
    pub stage: DirectStage,
    #[serde(default)]
    pub approved: bool,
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
    pub last_diff_jpg: Option<String>,
    #[serde(default)]
    pub last_blank_jpg: Option<String>,
    #[serde(default)]
    pub last_visual_diff: Option<Value>,
    #[serde(default)]
    pub last_qa: Option<Value>,
    #[serde(default)]
    pub last_judge: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_issues: Vec<Value>,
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

/// Render a zero-margin inset coordinate-ruler version of a slide (reference OR render):
/// - Preserves the exact 1:1 slide frame (`out_w = rw`, `out_h = rh`, ZERO outer margin!)
///   so multimodal vision encoders' normalized coordinates `(x/W, y/H)` align to the exact
///   canvas pixel without any margin-induced offset.
/// - Draws faint gridlines and compact inset axis tick labels along the top/left edges mapped
///   to `(canvas_w_px, canvas_h_px)`.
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
    let mut canvas = if rw == sw && rh == sh {
        src.clone()
    } else {
        image::imageops::resize(src, rw, rh, FilterType::Lanczos3)
    };

    let cw = canvas_w_px.max(1);
    let ch = canvas_h_px.max(1);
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
    let fill_pill = |img: &mut RgbImage, x0: u32, y0: u32, w: u32, h: u32| {
        let x1 = (x0 + w).min(img.width());
        let y1 = (y0 + h).min(img.height());
        for y in y0..y1 {
            for x in x0..x1 {
                let p = *img.get_pixel(x, y);
                img.put_pixel(x, y, blend(p, [252, 253, 255], 0.72));
            }
        }
    };

    // Vertical gridlines & compact inset X labels along the top edge.
    let mut cx = minor_step;
    while cx < cw {
        let is_major = cx.is_multiple_of(major_step);
        let gx = ((u64::from(cx) * u64::from(rw)) / u64::from(cw)).min(u64::from(rw - 1)) as u32;
        let alpha = if is_major { 0.14 } else { 0.06 };
        for y in 0..rh {
            let p = *canvas.get_pixel(gx, y);
            canvas.put_pixel(gx, y, blend(p, [25, 115, 210], alpha));
        }
        let tick_h = if is_major { 6u32 } else { 3u32 };
        for ty in 0..tick_h.min(rh) {
            canvas.put_pixel(gx, ty, Rgb([30, 50, 80]));
        }
        if is_major {
            let label = cx.to_string();
            let text_w = (label.len() as u32) * 6;
            let lx = gx.saturating_sub(text_w / 2).max(2);
            if lx + text_w + 2 < rw && rh > 18 {
                fill_pill(&mut canvas, lx.saturating_sub(1), 6, text_w + 2, 10);
                draw_bitmap_number_scaled(&mut canvas, lx, 7, &label, Rgb([20, 35, 65]), 1);
            }
        }
        cx += minor_step;
    }

    // Horizontal gridlines & compact inset Y labels along the left edge.
    let mut cy = minor_step;
    while cy < ch {
        let is_major = cy.is_multiple_of(major_step);
        let gy = ((u64::from(cy) * u64::from(rh)) / u64::from(ch)).min(u64::from(rh - 1)) as u32;
        let alpha = if is_major { 0.14 } else { 0.06 };
        for x in 0..rw {
            let p = *canvas.get_pixel(x, gy);
            canvas.put_pixel(x, gy, blend(p, [25, 115, 210], alpha));
        }
        let tick_w = if is_major { 6u32 } else { 3u32 };
        for tx in 0..tick_w.min(rw) {
            canvas.put_pixel(tx, gy, Rgb([30, 50, 80]));
        }
        if is_major {
            let label = cy.to_string();
            let text_w = (label.len() as u32) * 6;
            let ly = gy.saturating_sub(3).max(2);
            if text_w + 10 < rw && ly + 10 < rh {
                fill_pill(&mut canvas, 6, ly.saturating_sub(1), text_w + 2, 10);
                draw_bitmap_number_scaled(&mut canvas, 7, ly, &label, Rgb([20, 35, 65]), 1);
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

pub(crate) fn escalate_repair_effort(base: &str, build_rounds_done: u32) -> &'static str {
    match (base, build_rounds_done) {
        ("off", _) => "off",
        (_, 0) => match base {
            "medium" => "medium",
            "high" => "high",
            "max" => "max",
            _ => "low",
        },
        ("low", _) => "medium",
        _ => "high",
    }
}

pub(crate) fn judge_effort_for(base: &str) -> &'static str {
    match base {
        "off" => "off",
        "medium" => "medium",
        "high" | "max" => "high",
        _ => "low",
    }
}

/// Phase A + B of `workflow_driver(op="next")` in `direct` mode:
/// 1. Process any newly written author or judge replies in parallel;
/// 2. Emit the next `build`, `judge`, or `repair` job per unfinished page,
///    respecting `exclude_items`, `limit`, and the MCP payload byte cap.
#[allow(clippy::too_many_arguments)]
pub fn step_direct(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    page_ids: &[String],
    shared_brief: &str,
    effort: &str,
    temperature: f64,
    min_score: u8,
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
                        process_page_reply(
                            workspace,
                            short_id,
                            coordinator,
                            &pid,
                            state,
                            reply_rel,
                            min_score,
                        )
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
        let judge_score = state.last_judge.as_ref().and_then(|j| j["score"].as_u64());
        let mismatch_pct = state
            .last_visual_diff
            .as_ref()
            .and_then(|d| d["mismatch_pct"].as_f64());
        page_summaries.push(json!({
            "id": pid,
            "done": state.done,
            "approved": state.approved,
            "stage": state.stage,
            "turn": state.turn,
            "attempts": state.attempts,
            "hard_issues": qa_issues,
            "judge_score": judge_score,
            "mismatch_pct": mismatch_pct,
            "harness_issues": state.harness_issues,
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
        let output_path = expected_reply_path(short_id, pid, state.attempts);
        let job = match state.stage {
            DirectStage::Judge => {
                let (attachments, prompt) =
                    build_judge_prompt(&prep, &state, shared_brief, min_score);
                json!({
                    "item": pid,
                    "phase": "judge",
                    "role": "judge",
                    "identity": format!("session:direct-{short_id}-{pid}-judge"),
                    "serial_group": Value::Null,
                    "system_instructions": JUDGE_SYSTEM_PROMPT,
                    "attachments": attachments,
                    "prompt": prompt,
                    "allowed_tools": [],
                    "max_model_calls": 2,
                    "fresh_session": true,
                    "effort": judge_effort_for(effort),
                    "temperature": temperature,
                    "max_output_tokens": 16384u32,
                    "output_path": output_path,
                    "state_key": format!("direct:{pid}:judge:a{}", state.attempts)
                })
            }
            DirectStage::Build | DirectStage::Repair => {
                let phase = if state.stage == DirectStage::Build {
                    "build"
                } else {
                    "repair"
                };
                let max_out = 16384u32;
                let turn_effort = escalate_repair_effort(effort, state.turn);
                let (attachments, prompt) = build_direct_prompt(
                    workspace,
                    &prep,
                    &state,
                    phase,
                    shared_brief,
                    min_score,
                    max_out,
                );
                json!({
                    "item": pid,
                    "phase": phase,
                    "role": "author",
                    "identity": format!("session:direct-{short_id}-{pid}-author"),
                    "serial_group": Value::Null,
                    "system_instructions": DIRECT_SYSTEM_PROMPT,
                    "attachments": attachments,
                    "prompt": prompt,
                    "allowed_tools": [],
                    "max_model_calls": 2,
                    "fresh_session": true,
                    "effort": turn_effort,
                    "temperature": temperature,
                    "max_output_tokens": max_out,
                    "output_path": output_path,
                    "state_key": format!("direct:{pid}:{phase}:a{}", state.attempts)
                })
            }
            DirectStage::Done => continue,
        };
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
            "min_score": min_score,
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
    min_score: u8,
) -> Result<()> {
    let raw = fs::read_to_string(workspace.join(&reply_rel))
        .wrap_err_with(|| format!("read `{reply_rel}`"))?;
    let attempt = state.attempts;
    state.attempts += 1;
    state.consumed_outputs.push(reply_rel);

    if state.stage == DirectStage::Judge {
        return process_judge_reply(workspace, short_id, page_id, state, &raw, min_score);
    }

    let prep = load_prep(workspace, short_id, page_id)?;
    let parsed = match extract_json_object(&raw) {
        Ok(v) => v,
        Err(err) => {
            state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
            if state.attempts >= MAX_ATTEMPTS && state.last_spec_path.is_some() {
                state.done = true;
                state.stage = DirectStage::Done;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
    };

    let author_phase = if state.stage == DirectStage::Build {
        "build"
    } else {
        "repair"
    };
    for issue in extract_harness_issues(&parsed) {
        state.harness_issues.push(json!({
            "attempt": attempt,
            "role": "author",
            "phase": author_phase,
            "issue": issue
        }));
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
                    state.stage = DirectStage::Done;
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
            state.stage = DirectStage::Done;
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
    let diff_jpg_rel = format!("{dir_rel}/diff-a{attempt}.jpg");
    let mut diff_opt = None;
    let mut visual_diff_val = None;
    let cw_u = prep.canvas.width_px.round().max(1.0) as u32;
    let ch_u = prep.canvas.height_px.round().max(1.0) as u32;
    if render_png.is_file() {
        let render_rgb = image::open(&render_png)?.to_rgb8();
        save_ruler_overlay_jpeg(
            &render_rgb,
            &workspace.join(&render_jpg_rel),
            PREVIEW_WIDTH,
            cw_u,
            ch_u,
        )?;
        if let Ok(ref_img) = image::open(workspace.join(&prep.ref_path)) {
            let bg_rgb = prep
                .canvas_color
                .as_deref()
                .and_then(parse_hex_rgb)
                .unwrap_or([248, 246, 241]);
            let (diff_rgb, diff_json) =
                compute_visual_diff(&ref_img.to_rgb8(), &render_rgb, cw_u, ch_u, bg_rgb);
            save_ruler_overlay_jpeg(
                &diff_rgb,
                &workspace.join(&diff_jpg_rel),
                PREVIEW_WIDTH,
                cw_u,
                ch_u,
            )?;
            diff_opt = Some(diff_jpg_rel);
            visual_diff_val = Some(diff_json);
        }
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

    // Inspect fonts & run deterministic QA.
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
    state.last_diff_jpg = diff_opt;
    state.last_blank_jpg = blank_opt;
    state.last_visual_diff = visual_diff_val;
    state.last_qa = Some(qa);

    // Every completed build goes to the independent visual judge (never self-approved).
    if state.attempts >= MAX_ATTEMPTS {
        state.done = true;
        state.approved = false;
        state.stage = DirectStage::Done;
    } else {
        state.stage = DirectStage::Judge;
    }

    save_state(workspace, short_id, page_id, &state)
}

fn process_judge_reply(
    workspace: &Path,
    short_id: &str,
    page_id: &str,
    mut state: DirectPageState,
    raw: &str,
    min_score: u8,
) -> Result<()> {
    let parsed = match extract_json_object(raw) {
        Ok(v) => v,
        Err(err) => {
            state.last_error = Some(truncate_str(
                &format!("judge JSON parse error: {err:#}"),
                MAX_ERROR_CHARS,
            ));
            if state.attempts >= MAX_ATTEMPTS {
                state.done = true;
                state.approved = false;
                state.stage = DirectStage::Done;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
    };

    let raw_pass = parsed
        .get("pass")
        .or_else(|| parsed.get("accepted"))
        .and_then(Value::as_bool);
    let raw_score = parsed
        .get("score")
        .and_then(Value::as_u64)
        .map(|s| s.min(100) as u8);
    if raw_pass.is_none() && raw_score.is_none() {
        state.last_error = Some("judge reply missing `pass` and `score` fields".into());
        if state.attempts >= MAX_ATTEMPTS {
            state.done = true;
            state.approved = false;
            state.stage = DirectStage::Done;
        }
        return save_state(workspace, short_id, page_id, &state);
    }

    let score = raw_score.unwrap_or(if raw_pass == Some(true) { min_score } else { 0 });
    let pass = raw_pass.unwrap_or(score >= min_score);
    let defects: Vec<String> = parsed
        .get("defects")
        .or_else(|| parsed.get("issues"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| match v {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    Value::Object(_) => Some(v.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    let attempt = state.attempts.saturating_sub(1);
    for issue in extract_harness_issues(&parsed) {
        state.harness_issues.push(json!({
            "attempt": attempt,
            "role": "judge",
            "phase": "judge",
            "issue": issue
        }));
    }

    let qa_hard = state
        .last_qa
        .as_ref()
        .and_then(|q| q["hard_issues"].as_array())
        .map(Vec::len)
        .unwrap_or(0);

    state.last_error = None;
    state.last_judge = Some(json!({
        "pass": pass,
        "score": score,
        "defects": defects
    }));

    if pass && score >= min_score && qa_hard == 0 {
        state.approved = true;
        state.done = true;
        state.stage = DirectStage::Done;
    } else if state.turn >= MAX_BUILD_ROUNDS || state.attempts >= MAX_ATTEMPTS {
        state.approved = false;
        state.done = true;
        state.stage = DirectStage::Done;
    } else {
        state.stage = DirectStage::Repair;
    }

    save_state(workspace, short_id, page_id, &state)
}

pub(crate) fn extract_harness_issues(parsed: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let push_clean = |out: &mut Vec<String>, s: &str| {
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("n/a")
            || trimmed.eq_ignore_ascii_case("null")
        {
            return;
        }
        out.push(truncate_str(trimmed, MAX_ERROR_CHARS));
    };
    for key in ["harness_issue", "harness_issues"] {
        match parsed.get(key) {
            Some(Value::String(s)) => push_clean(&mut out, s),
            Some(Value::Array(arr)) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        push_clean(&mut out, s);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Pure-Rust objective visual diff between reference and rendered editable slide.
/// Computes global RGB mismatch, foreground ink IoU, and merged `[x,y,w,h]` hotspots
/// in canvas pixels, and produces a crimson-tinted overlay image highlighting discrepancies.
pub(crate) fn compute_visual_diff(
    ref_rgb: &RgbImage,
    render_rgb: &RgbImage,
    canvas_w: u32,
    canvas_h: u32,
    bg_rgb: [u8; 3],
) -> (RgbImage, Value) {
    const GRID_COLS: usize = 8;
    const GRID_ROWS: usize = 6;
    let cmp_w = 672u32;
    let cmp_h = ((f64::from(cmp_w) * f64::from(canvas_h.max(1)) / f64::from(canvas_w.max(1)))
        .round() as u32)
        .clamp(120, 672);

    let ref_small = image::imageops::resize(ref_rgb, cmp_w, cmp_h, FilterType::Triangle);
    let ren_small = image::imageops::resize(render_rgb, cmp_w, cmp_h, FilterType::Triangle);
    let mut overlay = ren_small.clone();

    let mut total_rgb_diff = 0.0f64;
    let mut mismatched_px = 0u64;
    let mut ink_inter = 0u64;
    let mut ink_union = 0u64;

    let mut cell_px = [0u64; GRID_COLS * GRID_ROWS];
    let mut cell_mis = [0u64; GRID_COLS * GRID_ROWS];
    let mut cell_ref_ink = [0u64; GRID_COLS * GRID_ROWS];
    let mut cell_ren_ink = [0u64; GRID_COLS * GRID_ROWS];

    let is_ink = |p: [u8; 3]| -> bool {
        let d = (i32::from(p[0]) - i32::from(bg_rgb[0])).abs()
            + (i32::from(p[1]) - i32::from(bg_rgb[1])).abs()
            + (i32::from(p[2]) - i32::from(bg_rgb[2])).abs();
        d > 32
    };

    // Neighborhood-tolerant pixel diff (±2px at 672px = ±4px canvas tolerance) ignores tiny
    // font-kerning/anti-aliasing jitter while brightly catching missing/shifted bars and blocks.
    let min_neighbor_diff = |img: &RgbImage, x: u32, y: u32, target: [u8; 3]| -> f64 {
        let mut best = 255.0f64;
        let x0 = x.saturating_sub(2);
        let y0 = y.saturating_sub(2);
        let x1 = (x + 2).min(cmp_w - 1);
        let y1 = (y + 2).min(cmp_h - 1);
        for ny in y0..=y1 {
            for nx in x0..=x1 {
                let q = img.get_pixel(nx, ny).0;
                let d = f64::from(
                    (i32::from(target[0]) - i32::from(q[0])).abs()
                        + (i32::from(target[1]) - i32::from(q[1])).abs()
                        + (i32::from(target[2]) - i32::from(q[2])).abs(),
                ) / 3.0;
                if d < best {
                    best = d;
                    if best <= 20.0 {
                        return best;
                    }
                }
            }
        }
        best
    };

    for y in 0..cmp_h {
        let r = ((y as usize * GRID_ROWS) / cmp_h as usize).min(GRID_ROWS - 1);
        for x in 0..cmp_w {
            let c = ((x as usize * GRID_COLS) / cmp_w as usize).min(GRID_COLS - 1);
            let ci = r * GRID_COLS + c;
            let p1 = ref_small.get_pixel(x, y).0;
            let p2 = ren_small.get_pixel(x, y).0;
            let dr = (i32::from(p1[0]) - i32::from(p2[0])).abs();
            let dg = (i32::from(p1[1]) - i32::from(p2[1])).abs();
            let db = (i32::from(p1[2]) - i32::from(p2[2])).abs();
            let direct_d = f64::from(dr + dg + db) / 3.0;
            total_rgb_diff += direct_d;

            let i1 = is_ink(p1);
            let i2 = is_ink(p2);
            if i1 && i2 {
                ink_inter += 1;
            }
            if i1 || i2 {
                ink_union += 1;
            }
            cell_px[ci] += 1;
            if i1 {
                cell_ref_ink[ci] += 1;
            }
            if i2 {
                cell_ren_ink[ci] += 1;
            }
            if direct_d > 32.0 {
                // Only count as a structural mismatch if neither ref nor render matches within ±2px.
                let tol_d = min_neighbor_diff(&ren_small, x, y, p1)
                    .max(min_neighbor_diff(&ref_small, x, y, p2));
                if tol_d > 32.0 {
                    mismatched_px += 1;
                    cell_mis[ci] += 1;
                    let nr = ((u16::from(p2[0]) * 50 + 225 * 50) / 100) as u8;
                    let ng = ((u16::from(p2[1]) * 50 + 32 * 50) / 100) as u8;
                    let nb = ((u16::from(p2[2]) * 50 + 32 * 50) / 100) as u8;
                    overlay.put_pixel(x, y, Rgb([nr, ng, nb]));
                }
            }
        }
    }

    let total_px = f64::from(cmp_w) * f64::from(cmp_h);
    let mean_rgb_diff = ((total_rgb_diff / total_px.max(1.0)) * 10.0).round() / 10.0;
    let mismatch_pct = ((mismatched_px as f64 / total_px.max(1.0)) * 1000.0).round() / 10.0;
    let ink_iou = if ink_union == 0 {
        1.0
    } else {
        ((ink_inter as f64 / ink_union as f64) * 1000.0).round() / 1000.0
    };

    // Flag cells with material structural or ink-density divergence (ignoring font-kerning jitter).
    let mut hot = [false; GRID_COLS * GRID_ROWS];
    for i in 0..(GRID_COLS * GRID_ROWS) {
        let n = cell_px[i].max(1) as f64;
        let mis_pct = (cell_mis[i] as f64 / n) * 100.0;
        let ref_pct = (cell_ref_ink[i] as f64 / n) * 100.0;
        let ren_pct = (cell_ren_ink[i] as f64 / n) * 100.0;
        if mis_pct >= 12.0 || (ref_pct - ren_pct).abs() >= 8.0 {
            hot[i] = true;
        }
    }

    let mut visited = [false; GRID_COLS * GRID_ROWS];
    let mut regions: Vec<(f64, usize, usize, usize, usize, &'static str)> = Vec::new();
    for r in 0..GRID_ROWS {
        for c in 0..GRID_COLS {
            let start = r * GRID_COLS + c;
            if !hot[start] || visited[start] {
                continue;
            }
            let mut q = VecDeque::new();
            visited[start] = true;
            q.push_back((r, c));
            let (mut r0, mut c0, mut r1, mut c1) = (r, c, r, c);
            let (mut sum_px, mut sum_mis, mut sum_ref, mut sum_ren) = (0u64, 0u64, 0u64, 0u64);
            while let Some((cr, cc)) = q.pop_front() {
                let idx = cr * GRID_COLS + cc;
                r0 = r0.min(cr);
                c0 = c0.min(cc);
                r1 = r1.max(cr);
                c1 = c1.max(cc);
                sum_px += cell_px[idx];
                sum_mis += cell_mis[idx];
                sum_ref += cell_ref_ink[idx];
                sum_ren += cell_ren_ink[idx];
                for (dr, dc) in [(-1i32, 0), (1, 0), (0, -1), (0, 1)] {
                    let nr = cr as i32 + dr;
                    let nc = cc as i32 + dc;
                    if nr >= 0 && nr < GRID_ROWS as i32 && nc >= 0 && nc < GRID_COLS as i32 {
                        let ni = nr as usize * GRID_COLS + nc as usize;
                        if hot[ni] && !visited[ni] {
                            visited[ni] = true;
                            q.push_back((nr as usize, nc as usize));
                        }
                    }
                }
            }
            let n = sum_px.max(1) as f64;
            let mis_pct = (sum_mis as f64 / n) * 100.0;
            let ref_pct = (sum_ref as f64 / n) * 100.0;
            let ren_pct = (sum_ren as f64 / n) * 100.0;
            let kind = if ref_pct > ren_pct + 4.0 {
                "missing_content"
            } else if ren_pct > ref_pct + 4.0 {
                "extra_or_occluding"
            } else {
                "shifted_or_wrong_color"
            };
            regions.push((mis_pct, c0, r0, c1, r1, kind));
        }
    }
    regions.sort_by(|a, b| b.0.total_cmp(&a.0));
    regions.truncate(6);

    let mut hotspots = Vec::with_capacity(regions.len());
    for (mis_pct, c0, r0, c1, r1, kind) in &regions {
        let bx0 = ((c0 * canvas_w as usize) / GRID_COLS) as u32;
        let by0 = ((r0 * canvas_h as usize) / GRID_ROWS) as u32;
        let bx1 = (((c1 + 1) * canvas_w as usize) / GRID_COLS) as u32;
        let by1 = (((r1 + 1) * canvas_h as usize) / GRID_ROWS) as u32;
        hotspots.push(json!({
            "box_px": [bx0, by0, bx1.saturating_sub(bx0), by1.saturating_sub(by0)],
            "mismatch_pct": (mis_pct * 10.0).round() / 10.0,
            "kind": kind
        }));

        // Draw crisp 2px red rectangle outline on overlay image.
        let ox0 = ((c0 * cmp_w as usize) / GRID_COLS) as u32;
        let oy0 = ((r0 * cmp_h as usize) / GRID_ROWS) as u32;
        let ox1 = ((((c1 + 1) * cmp_w as usize) / GRID_COLS) as u32).min(cmp_w - 1);
        let oy1 = ((((r1 + 1) * cmp_h as usize) / GRID_ROWS) as u32).min(cmp_h - 1);
        let red = Rgb([220, 28, 28]);
        for x in ox0..=ox1 {
            for t in 0..2 {
                overlay.put_pixel(x, (oy0 + t).min(cmp_h - 1), red);
                overlay.put_pixel(x, oy1.saturating_sub(t), red);
            }
        }
        for y in oy0..=oy1 {
            for t in 0..2 {
                overlay.put_pixel((ox0 + t).min(cmp_w - 1), y, red);
                overlay.put_pixel(ox1.saturating_sub(t), y, red);
            }
        }
    }

    let summary = json!({
        "mean_rgb_diff": mean_rgb_diff,
        "mismatch_pct": mismatch_pct,
        "ink_iou": ink_iou,
        "hotspots": hotspots
    });
    (overlay, summary)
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
            let wants_remove = iobj.get("remove").and_then(Value::as_bool) == Some(true)
                || iobj.get("delete").and_then(Value::as_bool) == Some(true)
                || iobj.get("deleted").and_then(Value::as_bool) == Some(true);
            if wants_remove {
                if let Some(id) = id {
                    current.retain(|v| v.get("id").and_then(Value::as_str) != Some(id));
                }
                continue;
            }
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

pub(crate) fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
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
    let clean_shapes = author
        .get("shapes")
        .and_then(Value::as_array)
        .map(|raw_shapes| {
            normalize_native_shapes(raw_shapes, cw, ch, true, 1.25, &mut used_layer_ids)
        })
        .unwrap_or_default();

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

/// Normalize raw model-emitted shape specs into strict DeckCraft `NativeShape` JSON,
/// shared by both `pptx_direct` (canvas pixels, `round_boxes=true`) and `pptx_restyle`
/// (slide points, `round_boxes=false`).
pub(crate) fn normalize_native_shapes(
    raw_shapes: &[Value],
    cw: f64,
    ch: f64,
    round_boxes: bool,
    default_border_pt: f64,
    used_ids: &mut BTreeSet<String>,
) -> Vec<Value> {
    let min_dim = if round_boxes { 2.0 } else { 0.5 };
    let expanded_shapes = expand_repeated_shapes(raw_shapes);
    let mut clean_shapes = Vec::with_capacity(expanded_shapes.len());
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
        let preset = sobj
            .get("preset")
            .and_then(Value::as_str)
            .map(normalize_shape_preset)
            .unwrap_or("roundRect");
        let mut neg_line_path: Option<String> = None;
        if matches!(preset, "line" | "straightConnector1")
            && [x, y, w, h].iter().all(|v| v.is_finite())
            && (w < 0.0 || h < 0.0)
            && (w.abs() >= 1.0 || h.abs() >= 1.0)
        {
            let (x0, y0) = (x, y);
            let (x1, y1) = (x + w, y + h);
            let bx = x0.min(x1);
            let by = y0.min(y1);
            let bw = (x1 - x0).abs();
            let bh = (y1 - y0).abs();
            neg_line_path = Some(format!(
                "M {:.1} {:.1} L {:.1} {:.1}",
                x0 - bx,
                y0 - by,
                x1 - bx,
                y1 - by
            ));
            x = bx;
            y = by;
            w = bw;
            h = bh;
        }
        let zero_w = w <= 0.5 && h >= 4.0;
        let zero_h = h <= 0.5 && w >= 4.0;
        if ![x, y, w, h].iter().all(|v| v.is_finite())
            || w < 0.0
            || h < 0.0
            || ((w <= 0.0 || h <= 0.0) && !zero_w && !zero_h)
        {
            continue;
        }
        x = x.clamp(0.0, (cw - 1.0).max(0.0));
        y = y.clamp(0.0, (ch - 1.0).max(0.0));
        w = w.min(cw - x).max(if zero_w { 1.0 } else { min_dim });
        h = h.min(ch - y).max(if zero_h { 1.0 } else { min_dim });

        let base_id = sobj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("sh{:02}", idx + 1));
        let mut id = base_id.clone();
        let mut sfx = 2u32;
        while !used_ids.insert(id.clone()) {
            id = format!("{base_id}-{sfx}");
            sfx += 1;
        }

        let is_none_str = |s: &str| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "" | "none" | "transparent"
            )
        };
        let explicit_fill = sobj.get("fill").and_then(Value::as_str);
        let explicit_color = sobj.get("color").and_then(Value::as_str);
        let explicit_fill_none = explicit_fill.is_some_and(is_none_str);
        let explicit_fill_hex = explicit_fill.filter(|s| !is_none_str(s));
        let raw_color = if explicit_fill_none {
            "none"
        } else {
            explicit_fill_hex.or(explicit_color).unwrap_or("none")
        };
        let mut color = if is_none_str(raw_color) {
            "none".to_string()
        } else {
            normalize_hex_color(raw_color)
        };
        let mut border_color = sobj
            .get("border_color")
            .or_else(|| sobj.get("stroke"))
            .and_then(Value::as_str)
            .filter(|s| !is_none_str(s))
            .map(normalize_hex_color);
        let resolved_path = shape_path_from_obj(sobj, x, y, w, h)
            .or(neg_line_path)
            .or_else(|| {
                let wants_line =
                    border_color.is_some() || matches!(preset, "line" | "straightConnector1");
                if zero_h && wants_line {
                    let lw = if round_boxes { w.round() } else { w };
                    Some(format!("M 0.0 0.5 L {lw:.1} 0.5"))
                } else if zero_w && wants_line {
                    let lh = if round_boxes { h.round() } else { h };
                    Some(format!("M 0.5 0.0 L 0.5 {lh:.1}"))
                } else {
                    None
                }
            });
        let is_open_path = resolved_path
            .as_deref()
            .is_some_and(|p| !p.trim_end().ends_with(['Z', 'z']));
        let is_stroke_only_shape = matches!(
            preset,
            "line" | "straightConnector1" | "bentConnector3" | "curvedConnector3"
        ) || (is_open_path && explicit_fill_hex.is_none());
        if is_stroke_only_shape || explicit_fill_none {
            if border_color.is_none()
                && let Some(c) = explicit_color.filter(|s| !is_none_str(s))
            {
                border_color = Some(normalize_hex_color(c));
            }
            color = "none".to_string();
        }

        let box_val = if round_boxes {
            json!([x.round(), y.round(), w.round(), h.round()])
        } else {
            json!([x, y, w, h])
        };
        let mut item = Map::new();
        item.insert("id".into(), json!(id));
        item.insert("preset".into(), json!(preset));
        item.insert("box".into(), box_val);
        item.insert("color".into(), json!(color));
        if let Some(bc) = border_color {
            item.insert("border_color".into(), json!(bc));
            let bpt = sobj
                .get("border_pt")
                .or_else(|| sobj.get("stroke_pt"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(default_border_pt)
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
        if let Some(p) = resolved_path {
            item.insert("path".into(), json!(p));
        }
        if let Some(cr) = sobj
            .get("corner_radius_pt")
            .or_else(|| sobj.get("radius"))
            .or_else(|| sobj.get("corner_radius"))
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
    clean_shapes
}

/// Extract an SVG-style custom geometry `path` from a shape object.
/// Supports explicit string `"path": "M ... L ..."` as well as JSON polyline arrays
/// under either `"points"` or `"path"` (`[[x, y], ...]` / `[{"x": ..., "y": ...}]`,
/// with optional `"closed": true`), automatically converting absolute canvas points
/// inside `box` into local `[0..w, 0..h]`.
pub(crate) fn shape_path_from_obj(
    sobj: &Map<String, Value>,
    box_x: f64,
    box_y: f64,
    box_w: f64,
    box_h: f64,
) -> Option<String> {
    if let Some(p) = sobj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(p.to_string());
    }
    let path_obj = sobj.get("path").and_then(Value::as_object);
    if let Some(p) = path_obj
        .and_then(|o| o.get("d").or_else(|| o.get("path")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(p.to_string());
    }
    let arr = sobj
        .get("points")
        .and_then(Value::as_array)
        .or_else(|| sobj.get("path").and_then(Value::as_array))
        .or_else(|| {
            path_obj
                .and_then(|o| o.get("points"))
                .and_then(Value::as_array)
        })?;
    let mut pts: Vec<[f64; 2]> = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(pair) = item.as_array().filter(|a| a.len() >= 2)
            && let (Some(px), Some(py)) = (pair[0].as_f64(), pair[1].as_f64())
            && px.is_finite()
            && py.is_finite()
        {
            pts.push([px, py]);
        } else if let Some(obj) = item.as_object()
            && let (Some(px), Some(py)) = (
                obj.get("x").and_then(Value::as_f64),
                obj.get("y").and_then(Value::as_f64),
            )
            && px.is_finite()
            && py.is_finite()
        {
            pts.push([px, py]);
        }
    }
    if pts.len() < 2 {
        return None;
    }
    let looks_absolute = (box_x > 12.0 || box_y > 12.0)
        && pts.iter().all(|&[px, py]| {
            px >= box_x - 2.0
                && px <= box_x + box_w + 2.0
                && py >= box_y - 2.0
                && py <= box_y + box_h + 2.0
        })
        && pts
            .iter()
            .any(|&[px, py]| px > box_w + 2.0 || py > box_h + 2.0);
    let mut out = String::new();
    for (idx, &[px, py]) in pts.iter().enumerate() {
        let lx = if looks_absolute { px - box_x } else { px };
        let ly = if looks_absolute { py - box_y } else { py };
        if idx == 0 {
            out.push_str(&format!("M {lx:.1} {ly:.1}"));
        } else {
            out.push_str(&format!(" L {lx:.1} {ly:.1}"));
        }
    }
    let is_closed = sobj.get("closed").and_then(Value::as_bool).or_else(|| {
        path_obj
            .and_then(|o| o.get("closed"))
            .and_then(Value::as_bool)
    }) == Some(true);
    if is_closed {
        out.push_str(" Z");
    }
    Some(out)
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
    let slide_area = (prep.canvas.width_px * prep.canvas.height_px).max(1.0);
    let opaque_shields: Vec<(usize, i64, [f64; 4])> = shapes
        .iter()
        .enumerate()
        .filter_map(|(idx, sh)| {
            let filled = sh["color"]
                .as_str()
                .is_some_and(|c| !c.eq_ignore_ascii_case("none"));
            let is_pill_or_card = matches!(
                sh["preset"].as_str(),
                Some("rect" | "roundRect" | "ellipse")
            ) && sh.get("path").is_none();
            if !filled || !is_pill_or_card {
                return None;
            }
            let a = sh["box"].as_array().filter(|a| a.len() == 4)?;
            let b = [
                a[0].as_f64().unwrap_or(0.0),
                a[1].as_f64().unwrap_or(0.0),
                a[2].as_f64().unwrap_or(0.0),
                a[3].as_f64().unwrap_or(0.0),
            ];
            if b[2] * b[3] >= slide_area * 0.25 {
                return None;
            }
            let z = sh["z"].as_i64().unwrap_or(-10);
            Some((idx, z, b))
        })
        .collect();

    for (s_idx, s) in shapes.iter().enumerate() {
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
        let path_str = s.get("path").and_then(Value::as_str);
        let is_filled = s["color"]
            .as_str()
            .is_some_and(|c| !c.eq_ignore_ascii_case("none"));
        let is_connector = (path_str.is_some() && (!is_filled || s.get("border_color").is_some()))
            || matches!(
                s["preset"].as_str(),
                Some("line" | "straightConnector1" | "bentConnector3" | "curvedConnector3")
            )
            || (!is_filled
                && !matches!(
                    s["preset"].as_str(),
                    Some("ellipse" | "donut" | "diamond" | "triangle" | "star5")
                )
                && sb[2].min(sb[3]) <= 45.0);
        if is_connector {
            let conn_z = s["z"].as_i64().unwrap_or(-10);
            let rot = s["rotation"].as_f64().unwrap_or(0.0);
            let path_segs = path_str
                .map(|p| path_to_canvas_segments(p, sb, rot))
                .filter(|segs| !segs.is_empty());
            for &(tid, tb) in &boxes {
                let shielded_by_pill = opaque_shields.iter().any(|&(sh_idx, sh_z, sh_b)| {
                    if sh_idx == s_idx || (sh_z, sh_idx) <= (conn_z, s_idx) {
                        return false;
                    }
                    let ix = (sh_b[0] + sh_b[2]).min(tb[0] + tb[2]) - sh_b[0].max(tb[0]);
                    let iy = (sh_b[1] + sh_b[3]).min(tb[1] + tb[3]) - sh_b[1].max(tb[1]);
                    if ix <= 0.0 || iy <= 0.0 {
                        return false;
                    }
                    (ix * iy) / (tb[2] * tb[3]).max(1.0) >= 0.85
                });
                if shielded_by_pill {
                    continue;
                }
                let hits = if let Some(segs) = &path_segs {
                    // Test the central glyph core rather than outer font-padding/descender margins
                    // so data labels perched just above a chart trendline or baseline do not false-positive.
                    let inset_x = 4.0f64.min(tb[2] * 0.15);
                    let inset_y = 6.0f64.min(tb[3] * 0.26);
                    let inner = [
                        tb[0] + inset_x,
                        tb[1] + inset_y,
                        (tb[2] - 2.0 * inset_x).max(1.0),
                        (tb[3] - 2.0 * inset_y).max(1.0),
                    ];
                    let inside_len: f64 = segs
                        .iter()
                        .map(|&(p0, p1)| segment_rect_clipped_len(p0, p1, inner))
                        .sum();
                    inside_len > 14.0
                } else {
                    let ix = (sb[0] + sb[2]).min(tb[0] + tb[2] - 4.0) - sb[0].max(tb[0] + 4.0);
                    let iy = (sb[1] + sb[3]).min(tb[1] + tb[3] - 4.0) - sb[1].max(tb[1] + 4.0);
                    (ix > 14.0 && iy > 3.0) || (iy > 14.0 && ix > 3.0)
                };
                if hits {
                    hard_issues.push(json!({
                        "code": "CONNECTOR_HITS_TEXT",
                        "shape_id": sid,
                        "text_id": tid,
                        "shape_box": sb,
                        "text_box": tb,
                        "fix": format!("Adjust connector `{sid}` path/box or shift `{tid}` so the line does not cross text")
                    }));
                }
            }
        }
        // Check filled legend swatches or horizontal chart bars colliding with external text labels.
        let is_rect_bar = matches!(s["preset"].as_str(), Some("rect" | "roundRect"));
        if !is_connector && is_filled && is_rect_bar {
            let sx0 = sb[0];
            let sy0 = sb[1];
            let sx1 = sb[0] + sb[2];
            let sy1 = sb[1] + sb[3];
            let is_swatch = sb[2] <= 26.0 && sb[3] <= 26.0;
            let is_hbar = sb[2] >= 24.0 && sb[3] >= 6.0 && sb[3] <= 56.0 && sb[2] <= 720.0;
            if is_swatch || is_hbar {
                for &(tid, tb) in &boxes {
                    let tx0 = tb[0];
                    let ty0 = tb[1];
                    let tx1 = tb[0] + tb[2];
                    let ty1 = tb[1] + tb[3];
                    let ix = sx1.min(tx1) - sx0.max(tx0);
                    let iy = sy1.min(ty1) - sy0.max(ty0);
                    if is_swatch && tb[2] >= 35.0 && ix > 1.0 && iy > 3.0 {
                        hard_issues.push(json!({
                            "code": "BAR_OVERLAPS_TEXT",
                            "shape_id": sid,
                            "text_id": tid,
                            "fix": format!("Shift legend swatch `{sid}` left or shift `{tid}` x >= {} so they do not overlap", (sx1 + 6.0).round())
                        }));
                    } else if is_hbar && iy > 5.0 && ix > 10.0 {
                        let pokes_right = tx0 < sx1 - 8.0 && tx1 > sx1 + 10.0;
                        let pokes_left = tx0 < sx0 - 10.0 && tx1 > sx0 + 8.0;
                        if pokes_right || pokes_left {
                            hard_issues.push(json!({
                                "code": "BAR_OVERLAPS_TEXT",
                                "shape_id": sid,
                                "text_id": tid,
                                "shape_box": sb,
                                "text_box": tb,
                                "fix": format!("Adjust bar `{sid}` width/position or shift label `{tid}` clear of the bar edge")
                            }));
                        }
                    }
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
            .filter(|c| !c.is_whitespace() && !matches!(c, '•' | '·' | '×' | '-' | '—' | '–'))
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
    let mut ocr_single_digits = 0usize;
    for line in &prep.ocr_lines {
        let nl = norm(&line.text);
        if nl.chars().count() == 1 && nl.chars().all(|c| c.is_ascii_digit()) {
            ocr_single_digits += 1;
        }
        if nl.chars().count() >= 2 && !all_norm.contains(&nl) {
            missing_ocr.push(line.text.clone());
        }
    }
    if !missing_ocr.is_empty() {
        warnings.push(json!({ "code": "OCR_LINES_UNMATCHED", "lines": missing_ocr }));
    }
    if ocr_single_digits >= 4 {
        let kept_single_digits = texts
            .iter()
            .filter_map(|t| t["text"].as_str())
            .filter(|t| {
                let s = t.trim();
                s.len() == 1 && s.chars().all(|c| c.is_ascii_digit())
            })
            .count();
        if kept_single_digits * 10 < ocr_single_digits * 7 {
            warnings.push(json!({
                "code": "NUMERIC_OCR_DROPPED",
                "ocr_digits": ocr_single_digits,
                "kept_digits": kept_single_digits,
                "detail": "Standalone numeric score/axis labels from OCR were dropped — verify against reference."
            }));
        }
    }

    json!({
        "text_count": texts.len(),
        "shape_count": shapes.len(),
        "artwork_count": page["artwork_layers"].as_array().map(Vec::len).unwrap_or(0),
        "hard_issues": hard_issues,
        "warnings": warnings
    })
}

fn build_judge_prompt(
    prep: &DirectPagePrep,
    state: &DirectPageState,
    shared_brief: &str,
    min_score: u8,
) -> (Vec<String>, String) {
    let mut attachments = vec![prep.ref_ruler.clone()];
    let mut legend_parts = vec!["(1) reference slide with pixel coordinate ruler"];
    if let Some(r) = &state.last_render_jpg {
        attachments.push(r.clone());
        legend_parts.push("(2) rendered editable PPTX slide with the same pixel ruler");
    }
    if let Some(d) = &state.last_diff_jpg {
        attachments.push(d.clone());
        legend_parts.push("(3) pixel-diff overlay highlighting mismatched regions in red");
    }
    if let Some(b) = &state.last_blank_jpg {
        attachments.push(b.clone());
        legend_parts.push("(4) text-stripped anti-cheat render (must show zero residual text)");
    }

    let mut prompt = format!(
        "Task: Independent visual audit of page `{}` (build round {}/{}, pass threshold: score >= {min_score} and zero hard QA issues).\n\
        Images: {}.\n\
        Canvas: `width_px={}`, `height_px={}`.\n\
        Inspect every red-highlighted diff region and compare Image (2) against Image (1) carefully:\n\
        - Check all chart bars, diverging bars, progress bars, dot matrices, trend curves, badges, cards, and dividers for exact presence, direction, length, alignment, and color.\n\
        - Check all titles, labels, footnotes, and numeric values (including single-digit scores beside dot strips/bars) for completeness, contrast, and clean separation from bars/lines/swatches.\n\
        - Check pictorial artwork/icons for clipping and verify Image (4) shows no residual text.\n\
        Reply with ONLY one JSON object: {{\"pass\":true/false,\"score\":0..100,\"defects\":[\"[x,y,w,h] ...\"],\"harness_issue\":\"\"}} (omit `harness_issue` when none).\n",
        prep.page_id,
        state.turn,
        MAX_BUILD_ROUNDS,
        legend_parts.join(", "),
        prep.canvas.width_px,
        prep.canvas.height_px,
    );

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Slide Brief]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }
    if let Some(vdiff) = &state.last_visual_diff {
        prompt.push_str("\n[Objective Pixel Diff vs Reference]\n");
        prompt.push_str(&serde_json::to_string(vdiff).unwrap_or_default());
        prompt.push('\n');
    }
    if let Some(qa) = &state.last_qa {
        prompt.push_str("\n[Deterministic QA Report]\n");
        prompt.push_str(&serde_json::to_string(qa).unwrap_or_default());
        prompt.push('\n');
    }
    if let Some(err) = &state.last_error {
        prompt.push_str("\n[Previous Judge Output Error]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }
    (attachments, prompt)
}

fn build_direct_prompt(
    workspace: &Path,
    prep: &DirectPagePrep,
    state: &DirectPageState,
    phase: &str,
    shared_brief: &str,
    min_score: u8,
    max_output_tokens: u32,
) -> (Vec<String>, String) {
    let mut attachments = vec![prep.ref_ruler.clone()];
    let ccol = prep.canvas_color.as_deref().unwrap_or("F8F6F1");

    let image_legend = if phase == "build" {
        if let Some(bg) = &prep.bg_preview {
            attachments.push(bg.clone());
            "Images: (1) reference slide with canvas-pixel coordinate ruler (200px major / 100px minor grid), (2) blank artwork background."
        } else {
            "Image: (1) reference slide with canvas-pixel coordinate ruler (200px major / 100px minor grid). Measure [x, y, w, h] directly from the ruler."
        }
    } else {
        let mut parts = vec!["(1) reference slide with pixel ruler"];
        if let Some(r) = &state.last_render_jpg {
            attachments.push(r.clone());
            parts.push("(2) your rendered editable PPTX slide with the same pixel ruler");
        }
        if let Some(d) = &state.last_diff_jpg {
            attachments.push(d.clone());
            parts.push("(3) pixel-diff overlay highlighting mismatched regions in red");
        }
        if let Some(b) = &state.last_blank_jpg {
            attachments.push(b.clone());
            parts.push("(4) text-stripped anti-cheat render (zero residual text)");
        }
        return build_repair_prompt_body(
            workspace,
            prep,
            state,
            shared_brief,
            min_score,
            max_output_tokens,
            attachments,
            &parts.join(", "),
        );
    };

    let has_seeded_ocr = !prep.ocr_lines.is_empty();
    let mode_note = if prep.is_raw_image {
        format!(
            "- Raw-image mode: base canvas is solid `#{ccol}`. Reconstruct cards, headers, pills, dividers, bars, chart marks, arrows, and connectors as editable `shapes` so users can edit data and colors in PowerPoint; place pictorial illustrations, 3D graphics, and line-art icons in `artwork` (overlapping text is auto-inpainted and uniform outer backdrop becomes transparent; max 40% slide area each).\n\
            - Z-order: container shapes automatically paint behind artwork, while smaller overlay shapes over larger artwork paint above; set explicit `z` (`-20..20`) whenever layering matters.\n"
        )
    } else {
        "- Paired-background mode: blank artwork background is supplied; focus on exact native `texts` plus optional `shapes`.\n".into()
    };
    let text_schema_note = if has_seeded_ocr {
        "- Pre-loaded OCR texts: `t01..tN` below are already placed at their measured coordinates, colors, sizes, and rotation. Emit only `upsert_texts` (and `remove_texts` only for genuine OCR garbage — keep real numeric scores, axis ticks, and labels!) to fix typos, apply bold/italic/alignment, add inline `runs` for mixed-color text, ensure high contrast on dark bars, or add any text OCR missed.\n"
    } else {
        "- Text: emit full `texts` array keeping all wording and numbers verbatim, `wrap:false` for single lines, `runs` for mixed-color lines, `font:\"Noto Sans SC\"`.\n"
    };
    let schema_block = if has_seeded_ocr {
        "Schema (return one valid minified JSON object):\n\
        {\n\
          \"upsert_texts\": [\n\
            {\"id\":\"t01\",\"bold\":true},\n\
            {\"id\":\"t18\",\"bold\":true,\"runs\":[{\"text\":\"AAIF\",\"color\":\"C49732\"},{\"text\":\" body \",\"color\":\"1A1A1A\"}]}\n\
          ],\n\
          \"remove_texts\": [],\n\
          \"shapes\": [\n\
            {\"id\":\"sh01\",\"preset\":\"roundRect\",\"box\":[x,y,w,h],\"color\":\"FFFFFF\",\"border_color\":\"C9A227\",\"border_pt\":1.5,\"corner_radius_pt\":8,\"z\":-10},\n\
            {\"id\":\"dots1\",\"preset\":\"ellipse\",\"box\":[x,y,14,14],\"color\":\"2D5A7B\",\"repeat\":{\"cols\":5,\"dx\":20,\"filled\":4,\"empty_color\":\"none\",\"empty_border_color\":\"9E978E\"}},\n\
            {\"id\":\"conn01\",\"box\":[x,y,w,h],\"color\":\"none\",\"border_color\":\"C9A227\",\"border_pt\":1.5,\"path\":\"M 0 0 L 80 0 L 120 40\",\"dash\":\"solid\",\"tail_end\":\"triangle\"}\n\
          ],\n\
          \"artwork\": [\n\
            {\"id\":\"art01\",\"box\":[x,y,w,h],\"source_crop\":[x,y,w,h],\"basis\":\"complete illustration or icon\"}\n\
          ]\n\
        }\n"
    } else {
        "Schema (return one valid minified JSON object):\n\
        {\n\
          \"texts\": [\n\
            {\"id\":\"t01\",\"text\":\"...\",\"box\":[x,y,w,h],\"size_pt\":28,\"color\":\"1A1A1A\",\"bold\":true,\"italic\":false,\"align\":\"left\",\"wrap\":false,\"rotation\":0}\n\
          ],\n\
          \"shapes\": [...],\n\
          \"artwork\": [...]\n\
        }\n"
    };

    let mut prompt = format!(
        "Task: Build page `{}` (round 1/{MAX_BUILD_ROUNDS}, max_output_tokens={max_output_tokens}, target judge score >= {min_score}).\n\
        {image_legend}\n\
        Canvas: `width_px={}`, `height_px={}`, `width_in={:.4}`, `height_in={:.4}`. Every `box` is `[left_x, top_y, width, height]` in canvas pixels.\n\
        {mode_note}\
        {text_schema_note}\
        {schema_block}\
        Guidelines:\n\
        - Shapes: presets include `rect`, `roundRect`, `ellipse`, `rightArrow`, `leftArrow`, `upArrow`, `downArrow`, `triangle`, `chevron`, `donut`, `diamond`, `line`, plus custom Bézier `path` (`M x y L x y C ... Z` in local `[0..w,0..h]`) with `color:\"none\"` for curves, connectors, and trend lines. Match chart bar start/end positions accurately against the pixel ruler and leave clear space between bars/legend swatches and adjacent text labels.\n\
        - Repeated micro-shapes (dot/rating matrices, tiled indicators, grid cells): represent each row/grid with one shape using `\"repeat\":{{\"cols\":5,\"rows\":1,\"dx\":20,\"dy\":0,\"filled\":4,\"empty_color\":\"none\",\"empty_border_color\":\"9E978E\"}}` (or optional `\"colors\":[...]`) so pure Rust expands them into crisp editable vectors.\n\
        - Artwork: measure the full outer bounds of each pictorial illustration or icon with ~12px margin so nothing is clipped.\n",
        prep.page_id,
        prep.canvas.width_px,
        prep.canvas.height_px,
        prep.canvas.width_in,
        prep.canvas.height_in,
    );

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
    if has_seeded_ocr {
        let seeded = seed_ocr_author(prep);
        prompt.push_str("\n[Pre-loaded OCR Texts (t01..tN — already placed on canvas; send only upsert_texts/remove_texts for edits)]\n");
        prompt.push_str(&serde_json::to_string(&seeded["texts"]).unwrap_or_default());
        prompt.push('\n');
    }
    if let Some(err) = &state.last_error {
        prompt.push_str("\n[Previous Build/Parse Error]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }

    (attachments, prompt)
}

#[allow(clippy::too_many_arguments)]
fn build_repair_prompt_body(
    workspace: &Path,
    prep: &DirectPagePrep,
    state: &DirectPageState,
    shared_brief: &str,
    min_score: u8,
    max_output_tokens: u32,
    attachments: Vec<String>,
    legend: &str,
) -> (Vec<String>, String) {
    let next_round = (state.turn + 1).min(MAX_BUILD_ROUNDS);
    let mut prompt = format!(
        "Task: Repair page `{}` based on the independent visual judge feedback and red pixel-diff overlay (build round {next_round}/{MAX_BUILD_ROUNDS}, max_output_tokens={max_output_tokens}, target judge score >= {min_score} and zero hard QA issues).\n\
        Images: {legend}.\n\
        Canvas: `width_px={}`, `height_px={}`.\n\
        Fix every judge defect, red diff hotspot, and hard QA issue in one complete delta patch (your repaired slide will be re-verified by the independent visual judge):\n\
        {{\"upsert_texts\":[...],\"remove_texts\":[...],\"upsert_shapes\":[...],\"remove_shapes\":[...],\"upsert_artwork\":[...],\"remove_artwork\":[...]}}\n\
        (Items merge by `id`; send only changed fields on existing IDs, or full fields for new IDs.)\n",
        prep.page_id, prep.canvas.width_px, prep.canvas.height_px,
    );

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Instructions]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }
    if let Some(judge) = &state.last_judge {
        prompt.push_str("\n[Independent Judge Verdict — address every defect]\n");
        prompt.push_str(&serde_json::to_string(judge).unwrap_or_default());
        prompt.push('\n');
    }
    if let Some(vdiff) = &state.last_visual_diff {
        prompt.push_str("\n[Objective Pixel Diff Hotspots]\n");
        prompt.push_str(&serde_json::to_string(vdiff).unwrap_or_default());
        prompt.push('\n');
    }
    if let Some(qa) = &state.last_qa {
        prompt.push_str("\n[Deterministic QA Report]\n");
        prompt.push_str(&serde_json::to_string(qa).unwrap_or_default());
        prompt.push('\n');
    }
    if let Some(ap) = &state.last_author_path
        && let Ok(raw) = fs::read_to_string(workspace.join(ap))
    {
        prompt.push_str("\n[Current Slide JSON]\n");
        prompt.push_str(&raw);
        prompt.push('\n');
    }
    if let Some(err) = &state.last_error {
        prompt.push_str("\n[Previous Build/Parse Error]\n");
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
    let mut audit_rows = Vec::with_capacity(page_ids.len());
    let mut all_harness_issues = Vec::new();
    let mut approved_slides = 0usize;
    let mut unapproved_slides = Vec::new();

    let combined_dir_rel = format!(".octos/direct/{short_id}/assembled");
    fs::create_dir_all(workspace.join(&combined_dir_rel))?;

    for pid in page_ids {
        let state = load_state(workspace, short_id, pid);
        if state.approved {
            approved_slides += 1;
        } else {
            unapproved_slides.push(pid.clone());
        }
        let hard_issues = state
            .last_qa
            .as_ref()
            .and_then(|q| q["hard_issues"].as_array())
            .map(Vec::len)
            .unwrap_or(0);
        for hi in &state.harness_issues {
            let mut row = hi.clone();
            if let Some(obj) = row.as_object_mut() {
                obj.insert("page".into(), json!(pid));
            }
            all_harness_issues.push(row);
        }
        audit_rows.push(json!({
            "id": pid,
            "approved": state.approved,
            "build_rounds": state.turn,
            "hard_issues": hard_issues,
            "judge": state.last_judge,
            "visual_diff": state.last_visual_diff,
            "harness_issues": state.harness_issues
        }));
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
        "status": if unapproved_slides.is_empty() { "assembled" } else { "assembled_with_unapproved_slides" },
        "mode": "direct",
        "deliverable": deliverable,
        "slide_count": page_ids.len(),
        "approved_slides": approved_slides,
        "unapproved_slides": unapproved_slides,
        "render_dir": render_dir,
        "rendered_slides": rendered_slides,
        "font_summary": inspect["font_summary"],
        "harness_issues": all_harness_issues,
        "pages": audit_rows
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

#[derive(Debug, Clone, Copy)]
enum PathToken {
    Cmd(char),
    Num(f64),
}

fn tokenize_svg_path(d: &str) -> Vec<PathToken> {
    let bytes = d.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() {
            out.push(PathToken::Cmd(b as char));
            i += 1;
            continue;
        }
        if b == b'-' || b == b'+' || b == b'.' || b.is_ascii_digit() {
            let start = i;
            if b == b'-' || b == b'+' {
                i += 1;
            }
            let mut seen_dot = false;
            while i < bytes.len() {
                let c = bytes[i];
                if c.is_ascii_digit() {
                    i += 1;
                } else if c == b'.' && !seen_dot {
                    seen_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                let exp_start = i;
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                let digits_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == digits_start {
                    i = exp_start;
                }
            }
            if let Ok(val) = d[start..i].parse::<f64>()
                && val.is_finite()
            {
                out.push(PathToken::Num(val));
            }
            continue;
        }
        i += 1;
    }
    out
}

/// Flatten an SVG `path` string (in local `[0..box_w, 0..box_h]` coordinates)
/// into canvas-pixel line segments, subdividing quadratic and cubic Béziers.
pub(crate) fn path_to_canvas_segments(
    path: &str,
    shape_box: [f64; 4],
    rotation_deg: f64,
) -> Vec<([f64; 2], [f64; 2])> {
    const BEZIER_STEPS: usize = 8;
    let tokens = tokenize_svg_path(path);
    let ox = shape_box[0];
    let oy = shape_box[1];
    let cx = shape_box[0] + shape_box[2] * 0.5;
    let cy = shape_box[1] + shape_box[3] * 0.5;
    let (sin_r, cos_r) = if rotation_deg.abs() > 1e-6 {
        rotation_deg.to_radians().sin_cos()
    } else {
        (0.0, 1.0)
    };
    let to_canvas = |p: [f64; 2]| -> [f64; 2] {
        let px = ox + p[0];
        let py = oy + p[1];
        if rotation_deg.abs() <= 1e-6 {
            [px, py]
        } else {
            let dx = px - cx;
            let dy = py - cy;
            [cx + dx * cos_r - dy * sin_r, cy + dx * sin_r + dy * cos_r]
        }
    };

    let mut segs = Vec::new();
    let mut cur = [0.0f64, 0.0];
    let mut sub_start = [0.0f64, 0.0];
    let mut last_ctrl: Option<[f64; 2]> = None;
    let mut last_cmd = '\0';
    let mut cmd = '\0';
    let mut i = 0usize;

    let take_nums = |tokens: &[PathToken], i: &mut usize, n: usize| -> Option<Vec<f64>> {
        if *i + n > tokens.len() {
            return None;
        }
        let mut nums = Vec::with_capacity(n);
        for k in 0..n {
            match tokens[*i + k] {
                PathToken::Num(v) => nums.push(v),
                PathToken::Cmd(_) => return None,
            }
        }
        *i += n;
        Some(nums)
    };

    while i < tokens.len() {
        if let PathToken::Cmd(c) = tokens[i] {
            cmd = c;
            i += 1;
            if matches!(cmd, 'Z' | 'z') {
                if (cur[0] - sub_start[0]).hypot(cur[1] - sub_start[1]) > 1e-3 {
                    segs.push((to_canvas(cur), to_canvas(sub_start)));
                }
                cur = sub_start;
                last_ctrl = None;
                last_cmd = cmd;
                continue;
            }
        }
        if cmd == '\0' {
            break;
        }
        match cmd {
            'M' | 'm' => {
                let Some(n) = take_nums(&tokens, &mut i, 2) else {
                    break;
                };
                cur = if cmd == 'm' {
                    [cur[0] + n[0], cur[1] + n[1]]
                } else {
                    [n[0], n[1]]
                };
                sub_start = cur;
                last_ctrl = None;
                last_cmd = cmd;
                // Per SVG path spec, subsequent pairs after M/m are implicit L/l.
                cmd = if cmd == 'm' { 'l' } else { 'L' };
            }
            'L' | 'l' => {
                let Some(n) = take_nums(&tokens, &mut i, 2) else {
                    break;
                };
                let next = if cmd == 'l' {
                    [cur[0] + n[0], cur[1] + n[1]]
                } else {
                    [n[0], n[1]]
                };
                segs.push((to_canvas(cur), to_canvas(next)));
                cur = next;
                last_ctrl = None;
                last_cmd = cmd;
            }
            'H' | 'h' => {
                let Some(n) = take_nums(&tokens, &mut i, 1) else {
                    break;
                };
                let next = [if cmd == 'h' { cur[0] + n[0] } else { n[0] }, cur[1]];
                segs.push((to_canvas(cur), to_canvas(next)));
                cur = next;
                last_ctrl = None;
                last_cmd = cmd;
            }
            'V' | 'v' => {
                let Some(n) = take_nums(&tokens, &mut i, 1) else {
                    break;
                };
                let next = [cur[0], if cmd == 'v' { cur[1] + n[0] } else { n[0] }];
                segs.push((to_canvas(cur), to_canvas(next)));
                cur = next;
                last_ctrl = None;
                last_cmd = cmd;
            }
            'C' | 'c' => {
                let Some(n) = take_nums(&tokens, &mut i, 6) else {
                    break;
                };
                let rel = cmd == 'c';
                let c1 = if rel {
                    [cur[0] + n[0], cur[1] + n[1]]
                } else {
                    [n[0], n[1]]
                };
                let c2 = if rel {
                    [cur[0] + n[2], cur[1] + n[3]]
                } else {
                    [n[2], n[3]]
                };
                let p3 = if rel {
                    [cur[0] + n[4], cur[1] + n[5]]
                } else {
                    [n[4], n[5]]
                };
                let mut prev = cur;
                for step in 1..=BEZIER_STEPS {
                    let t = step as f64 / BEZIER_STEPS as f64;
                    let u = 1.0 - t;
                    let pt = [
                        u * u * u * cur[0]
                            + 3.0 * u * u * t * c1[0]
                            + 3.0 * u * t * t * c2[0]
                            + t * t * t * p3[0],
                        u * u * u * cur[1]
                            + 3.0 * u * u * t * c1[1]
                            + 3.0 * u * t * t * c2[1]
                            + t * t * t * p3[1],
                    ];
                    segs.push((to_canvas(prev), to_canvas(pt)));
                    prev = pt;
                }
                cur = p3;
                last_ctrl = Some(c2);
                last_cmd = cmd;
            }
            'S' | 's' => {
                let Some(n) = take_nums(&tokens, &mut i, 4) else {
                    break;
                };
                let rel = cmd == 's';
                let c1 = if matches!(last_cmd, 'C' | 'c' | 'S' | 's')
                    && let Some(prev_c) = last_ctrl
                {
                    [2.0 * cur[0] - prev_c[0], 2.0 * cur[1] - prev_c[1]]
                } else {
                    cur
                };
                let c2 = if rel {
                    [cur[0] + n[0], cur[1] + n[1]]
                } else {
                    [n[0], n[1]]
                };
                let p3 = if rel {
                    [cur[0] + n[2], cur[1] + n[3]]
                } else {
                    [n[2], n[3]]
                };
                let mut prev = cur;
                for step in 1..=BEZIER_STEPS {
                    let t = step as f64 / BEZIER_STEPS as f64;
                    let u = 1.0 - t;
                    let pt = [
                        u * u * u * cur[0]
                            + 3.0 * u * u * t * c1[0]
                            + 3.0 * u * t * t * c2[0]
                            + t * t * t * p3[0],
                        u * u * u * cur[1]
                            + 3.0 * u * u * t * c1[1]
                            + 3.0 * u * t * t * c2[1]
                            + t * t * t * p3[1],
                    ];
                    segs.push((to_canvas(prev), to_canvas(pt)));
                    prev = pt;
                }
                cur = p3;
                last_ctrl = Some(c2);
                last_cmd = cmd;
            }
            'Q' | 'q' => {
                let Some(n) = take_nums(&tokens, &mut i, 4) else {
                    break;
                };
                let rel = cmd == 'q';
                let c1 = if rel {
                    [cur[0] + n[0], cur[1] + n[1]]
                } else {
                    [n[0], n[1]]
                };
                let p2 = if rel {
                    [cur[0] + n[2], cur[1] + n[3]]
                } else {
                    [n[2], n[3]]
                };
                let mut prev = cur;
                for step in 1..=BEZIER_STEPS {
                    let t = step as f64 / BEZIER_STEPS as f64;
                    let u = 1.0 - t;
                    let pt = [
                        u * u * cur[0] + 2.0 * u * t * c1[0] + t * t * p2[0],
                        u * u * cur[1] + 2.0 * u * t * c1[1] + t * t * p2[1],
                    ];
                    segs.push((to_canvas(prev), to_canvas(pt)));
                    prev = pt;
                }
                cur = p2;
                last_ctrl = Some(c1);
                last_cmd = cmd;
            }
            'T' | 't' => {
                let Some(n) = take_nums(&tokens, &mut i, 2) else {
                    break;
                };
                let rel = cmd == 't';
                let c1 = if matches!(last_cmd, 'Q' | 'q' | 'T' | 't')
                    && let Some(prev_c) = last_ctrl
                {
                    [2.0 * cur[0] - prev_c[0], 2.0 * cur[1] - prev_c[1]]
                } else {
                    cur
                };
                let p2 = if rel {
                    [cur[0] + n[0], cur[1] + n[1]]
                } else {
                    [n[0], n[1]]
                };
                let mut prev = cur;
                for step in 1..=BEZIER_STEPS {
                    let t = step as f64 / BEZIER_STEPS as f64;
                    let u = 1.0 - t;
                    let pt = [
                        u * u * cur[0] + 2.0 * u * t * c1[0] + t * t * p2[0],
                        u * u * cur[1] + 2.0 * u * t * c1[1] + t * t * p2[1],
                    ];
                    segs.push((to_canvas(prev), to_canvas(pt)));
                    prev = pt;
                }
                cur = p2;
                last_ctrl = Some(c1);
                last_cmd = cmd;
            }
            'A' | 'a' => {
                let Some(n) = take_nums(&tokens, &mut i, 7) else {
                    break;
                };
                let next = if cmd == 'a' {
                    [cur[0] + n[5], cur[1] + n[6]]
                } else {
                    [n[5], n[6]]
                };
                segs.push((to_canvas(cur), to_canvas(next)));
                cur = next;
                last_ctrl = None;
                last_cmd = cmd;
            }
            _ => break,
        }
    }
    segs
}

/// Exact Liang-Barsky clip: returns the length of segment `p0 -> p1` lying inside `rect`.
pub(crate) fn segment_rect_clipped_len(p0: [f64; 2], p1: [f64; 2], rect: [f64; 4]) -> f64 {
    let dx = p1[0] - p0[0];
    let dy = p1[1] - p0[1];
    let seg_len = dx.hypot(dy);
    if seg_len <= 1e-6 {
        return 0.0;
    }
    let xmin = rect[0];
    let ymin = rect[1];
    let xmax = rect[0] + rect[2];
    let ymax = rect[1] + rect[3];
    let mut t0 = 0.0f64;
    let mut t1 = 1.0f64;
    let tests = [
        (-dx, p0[0] - xmin),
        (dx, xmax - p0[0]),
        (-dy, p0[1] - ymin),
        (dy, ymax - p0[1]),
    ];
    for (p, q) in tests {
        if p.abs() <= 1e-12 {
            if q < 0.0 {
                return 0.0;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return 0.0;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return 0.0;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    if t1 <= t0 { 0.0 } else { (t1 - t0) * seg_len }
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

    #[test]
    fn compute_visual_diff_flags_missing_bar_and_extra_block() {
        let bg = [248u8, 246, 241];
        let mut reference = RgbImage::from_pixel(640, 360, Rgb(bg));
        // Reference has a dark teal bar on the right half.
        for y in 120..180 {
            for x in 360..580 {
                reference.put_pixel(x, y, Rgb([60, 90, 96]));
            }
        }
        // Identical render -> zero hotspots, ink_iou == 1.0.
        let (_, same) = compute_visual_diff(&reference, &reference, 1280, 720, bg);
        assert_eq!(same["mismatch_pct"], 0.0);
        assert_eq!(same["ink_iou"], 1.0);
        assert!(same["hotspots"].as_array().unwrap().is_empty());

        // Missing right bar + stray dark block on bottom-left.
        let mut broken = RgbImage::from_pixel(640, 360, Rgb(bg));
        for y in 260..320 {
            for x in 40..180 {
                broken.put_pixel(x, y, Rgb([120, 60, 58]));
            }
        }
        let (_, diff) = compute_visual_diff(&reference, &broken, 1280, 720, bg);
        assert!(diff["mismatch_pct"].as_f64().unwrap() > 2.0);
        assert_eq!(diff["ink_iou"], 0.0);
        let spots = diff["hotspots"].as_array().unwrap();
        assert!(
            spots.iter().any(|s| s["kind"] == "missing_content"),
            "expected missing_content hotspot: {diff}"
        );
        assert!(
            spots.iter().any(|s| s["kind"] == "extra_or_occluding"),
            "expected extra_or_occluding hotspot: {diff}"
        );
    }

    #[test]
    fn qa_flags_bar_and_swatch_overlapping_text_without_flagging_enclosed_badge() {
        let prep = DirectPagePrep {
            page_id: "P08".into(),
            ref_path: "ref.png".into(),
            ref_sha256: "abc".into(),
            bg_path: "bg.png".into(),
            bg_sha256: "def".into(),
            is_raw_image: true,
            canvas_color: Some("F8F6F1".into()),
            canvas: CanvasSpec {
                width_px: 1344.0,
                height_px: 756.0,
                width_in: 13.3333,
                height_in: 7.5,
            },
            ref_ruler: "ref-ruler.jpg".into(),
            bg_preview: None,
            ocr_lines: vec![
                MeasuredLine {
                    text: "5".into(),
                    box_px: [300.0, 200.0, 14.0, 18.0],
                    color: "1A1A1A".into(),
                    approx_pt: 12.0,
                    rotation: 0.0,
                    quad: None,
                },
                MeasuredLine {
                    text: "4".into(),
                    box_px: [400.0, 200.0, 14.0, 18.0],
                    color: "1A1A1A".into(),
                    approx_pt: 12.0,
                    rotation: 0.0,
                    quad: None,
                },
                MeasuredLine {
                    text: "3".into(),
                    box_px: [500.0, 200.0, 14.0, 18.0],
                    color: "1A1A1A".into(),
                    approx_pt: 12.0,
                    rotation: 0.0,
                    quad: None,
                },
                MeasuredLine {
                    text: "1".into(),
                    box_px: [600.0, 200.0, 14.0, 18.0],
                    color: "1A1A1A".into(),
                    approx_pt: 12.0,
                    rotation: 0.0,
                    quad: None,
                },
            ],
            inputs_excerpt: Value::Null,
        };
        let spec = json!({
            "styles": { "s": { "size_pt": 12.0, "wrap": false, "bold": false } },
            "pages": [{
                "texts": [
                    { "id": "t_leg", "text": "Revenue ($bn)", "style": "s", "box": [110.0, 100.0, 140.0, 20.0] },
                    { "id": "t_val", "text": "$137.8bn (+41%)", "style": "s", "box": [380.0, 200.0, 160.0, 22.0] },
                    { "id": "t_badge", "text": "41.3%", "style": "s", "box": [820.0, 202.0, 56.0, 20.0] }
                ],
                "native_shapes": [
                    { "id": "swatch", "preset": "rect", "color": "3F5359", "box": [104.0, 102.0, 16.0, 16.0] },
                    { "id": "hbar", "preset": "rect", "color": "3F5359", "box": [200.0, 198.0, 210.0, 24.0] },
                    { "id": "pill", "preset": "roundRect", "color": "3F5359", "box": [808.0, 196.0, 80.0, 32.0] }
                ]
            }]
        });
        let qa = run_deterministic_qa(&prep, &spec, &Value::Null);
        let issues = qa["hard_issues"].as_array().unwrap();
        assert!(
            issues
                .iter()
                .any(|i| i["code"] == "BAR_OVERLAPS_TEXT" && i["shape_id"] == "swatch"),
            "expected swatch collision: {qa}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i["code"] == "BAR_OVERLAPS_TEXT" && i["shape_id"] == "hbar"),
            "expected hbar collision: {qa}"
        );
        assert!(
            !issues.iter().any(|i| i["shape_id"] == "pill"),
            "centered badge pill must not false-positive: {qa}"
        );
        let warnings = qa["warnings"].as_array().unwrap();
        assert!(
            warnings.iter().any(|w| w["code"] == "NUMERIC_OCR_DROPPED"),
            "expected NUMERIC_OCR_DROPPED warning: {qa}"
        );
    }

    #[test]
    fn repair_effort_escalates_cleanly() {
        assert_eq!(escalate_repair_effort("off", 0), "off");
        assert_eq!(escalate_repair_effort("off", 1), "off");
        assert_eq!(escalate_repair_effort("off", 2), "off");
        assert_eq!(escalate_repair_effort("low", 0), "low");
        assert_eq!(escalate_repair_effort("low", 1), "medium");
        assert_eq!(escalate_repair_effort("medium", 1), "high");
        assert_eq!(judge_effort_for("off"), "off");
        assert_eq!(judge_effort_for("low"), "low");
        assert_eq!(judge_effort_for("medium"), "medium");
        assert_eq!(judge_effort_for("high"), "high");
    }

    #[test]
    fn shape_path_from_obj_converts_local_and_absolute_points_arrays() {
        let local = json!({
            "preset": "path",
            "points": [[0, 192], [120, 119], [240, 47], [360, 0]],
            "closed": false
        });
        assert_eq!(
            shape_path_from_obj(local.as_object().unwrap(), 188.0, 314.0, 360.0, 192.0).as_deref(),
            Some("M 0.0 192.0 L 120.0 119.0 L 240.0 47.0 L 360.0 0.0")
        );

        let abs = json!({
            "points": [{"x": 188, "y": 506}, {"x": 308, "y": 433}, {"x": 548, "y": 314}],
            "closed": true
        });
        assert_eq!(
            shape_path_from_obj(abs.as_object().unwrap(), 188.0, 314.0, 360.0, 192.0).as_deref(),
            Some("M 0.0 192.0 L 120.0 119.0 L 360.0 0.0 Z")
        );

        let explicit = json!({ "path": "M 0 0 L 10 10", "points": [[0, 0], [5, 5]] });
        assert_eq!(
            shape_path_from_obj(explicit.as_object().unwrap(), 0.0, 0.0, 10.0, 10.0).as_deref(),
            Some("M 0 0 L 10 10")
        );
    }

    #[test]
    fn ruler_overlay_preserves_exact_slide_dimensions_with_zero_outer_margin() {
        let dir = std::env::temp_dir().join(format!("octos-ruler-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = RgbImage::from_pixel(1344, 756, Rgb([248, 246, 241]));
        let dest = dir.join("ruler.jpg");
        save_ruler_overlay_jpeg(&src, &dest, PREVIEW_WIDTH, 1344, 756).unwrap();
        let loaded = image::open(&dest).unwrap();
        assert_eq!(loaded.width(), 1344);
        assert_eq!(loaded.height(), 756);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_segment_connector_qa_ignores_empty_diagonal_triangle_and_flags_true_crossing() {
        let prep = DirectPagePrep {
            page_id: "P17".into(),
            ref_path: "ref.png".into(),
            ref_sha256: "abc".into(),
            bg_path: "bg.png".into(),
            bg_sha256: "def".into(),
            is_raw_image: true,
            canvas_color: Some("F8F6F1".into()),
            canvas: CanvasSpec {
                width_px: 1344.0,
                height_px: 756.0,
                width_in: 13.3333,
                height_in: 7.5,
            },
            ref_ruler: "ref-ruler.jpg".into(),
            bg_preview: None,
            ocr_lines: vec![],
            inputs_excerpt: Value::Null,
        };
        let spec = json!({
            "styles": { "s": { "size_pt": 12.0, "wrap": false, "bold": false } },
            "pages": [{
                "texts": [
                    // Cleanly sits inside bull_line's AABB [188..548, 314..506] below the diagonal.
                    { "id": "t_clean_below", "text": "$15B Base", "style": "s", "box": [360.0, 445.0, 95.0, 22.0] },
                    // Data label perched right above the trendline (only bottom-right padding grazes the line).
                    { "id": "t_perched_above", "text": "$319.43", "style": "s", "box": [392.0, 331.0, 76.0, 26.0] },
                    // Actually crossed by bull_line segment (308,433) -> (428,361).
                    { "id": "t_crossed", "text": "$30B Bull", "style": "s", "box": [335.0, 385.0, 95.0, 22.0] },
                    // Cleanly nestled under cubic Bezier arch spanning [700..940, 200..320].
                    { "id": "t_under_arch", "text": "Compute", "style": "s", "box": [780.0, 275.0, 80.0, 22.0] },
                    // Sliced across the top crest of the cubic Bezier arch (~y=230).
                    { "id": "t_hits_arch", "text": "Overlap", "style": "s", "box": [780.0, 218.0, 80.0, 22.0] }
                ],
                "native_shapes": [
                    {
                        "id": "bull_line",
                        "preset": "roundRect",
                        "color": "none",
                        "border_color": "3B5C63",
                        "border_pt": 2.5,
                        "box": [188.0, 314.0, 360.0, 192.0],
                        "path": "M 0 192 L 120 119 L 240 47 L 360 0"
                    },
                    {
                        "id": "arch_arrow",
                        "preset": "roundRect",
                        "color": "none",
                        "border_color": "C49732",
                        "border_pt": 2.0,
                        "box": [700.0, 200.0, 240.0, 120.0],
                        "path": "M 0 120 C 0 0 240 0 240 120"
                    },
                    // Borderless filled confidence band behind text must not trigger connector QA.
                    {
                        "id": "fan_band",
                        "preset": "roundRect",
                        "color": "E8EFEF",
                        "box": [188.0, 314.0, 360.0, 192.0],
                        "path": "M 0 192 L 360 0 L 360 192 Z"
                    }
                ]
            }]
        });
        let qa = run_deterministic_qa(&prep, &spec, &Value::Null);
        let issues = qa["hard_issues"].as_array().unwrap();
        let connector_hits: Vec<(&str, &str)> = issues
            .iter()
            .filter(|i| i["code"] == "CONNECTOR_HITS_TEXT")
            .map(|i| {
                (
                    i["shape_id"].as_str().unwrap_or(""),
                    i["text_id"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert!(
            connector_hits.contains(&("bull_line", "t_crossed")),
            "expected diagonal crossing to be flagged: {connector_hits:?}"
        );
        assert!(
            !connector_hits.contains(&("bull_line", "t_clean_below")),
            "clean label inside empty diagonal AABB must not be flagged: {connector_hits:?}"
        );
        assert!(
            !connector_hits.contains(&("bull_line", "t_perched_above")),
            "data label perched cleanly above trendline must not false-positive: {connector_hits:?}"
        );
        assert!(
            connector_hits.contains(&("arch_arrow", "t_hits_arch")),
            "expected Bezier arch crossing to be flagged: {connector_hits:?}"
        );
        assert!(
            !connector_hits.contains(&("arch_arrow", "t_under_arch")),
            "label nestled under Bezier arch must not be flagged: {connector_hits:?}"
        );
        assert!(
            !connector_hits.iter().any(|&(sid, _)| sid == "fan_band"),
            "borderless filled path backdrop must not be flagged: {connector_hits:?}"
        );
    }

    #[test]
    fn harness_issues_extracted_and_recorded_on_judge_approval() {
        assert!(extract_harness_issues(&json!({"harness_issue": ""})).is_empty());
        assert!(extract_harness_issues(&json!({"harness_issue": "None"})).is_empty());
        assert_eq!(
            extract_harness_issues(&json!({"harness_issue": "Noto Sans SC lacks Black weight"})),
            vec!["Noto Sans SC lacks Black weight"]
        );
        assert_eq!(
            extract_harness_issues(&json!({"harness_issues": ["a", "", "b"]})),
            vec!["a", "b"]
        );

        let dir =
            std::env::temp_dir().join(format!("octos-harness-issue-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let state = DirectPageState {
            turn: 1,
            attempts: 2,
            stage: DirectStage::Judge,
            ..Default::default()
        };
        let reply = r#"{"pass":true,"score":93,"defects":[],"harness_issue":"Bundled Noto Sans SC Bold is lighter than reference Black display weight"}"#;
        process_judge_reply(&dir, "s1", "P01", state, reply, 90).unwrap();
        let saved = load_state(&dir, "s1", "P01");
        assert!(saved.approved);
        assert!(saved.done);
        assert_eq!(saved.harness_issues.len(), 1);
        assert_eq!(saved.harness_issues[0]["role"], "judge");
        assert_eq!(saved.harness_issues[0]["attempt"], 1);
        assert!(
            saved.harness_issues[0]["issue"]
                .as_str()
                .unwrap()
                .contains("Noto Sans SC")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_array_zero_thickness_lines_inline_remove_and_z_pill_shield() {
        // 1. Array under "path" key converts cleanly to SVG polyline.
        let path_arr = json!({
            "preset": "path",
            "path": [[0, 225], [120, 133], [240, 53], [360, 3]]
        });
        assert_eq!(
            shape_path_from_obj(path_arr.as_object().unwrap(), 190.0, 300.0, 360.0, 225.0)
                .as_deref(),
            Some("M 0.0 225.0 L 120.0 133.0 L 240.0 53.0 L 360.0 3.0")
        );

        // 2. merge_by_id honors {"id": "...", "remove": true} inside upsert_shapes.
        let cur = vec![
            json!({"id": "card_right", "preset": "rect"}),
            json!({"id": "keep_me", "preset": "rect"}),
        ];
        let ups = vec![
            json!({"id": "card_right", "remove": true}),
            json!({"id": "added", "preset": "line"}),
        ];
        let merged = merge_by_id(cur, Some(&ups), &BTreeSet::new());
        let ids: Vec<&str> = merged.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["keep_me", "added"]);

        // 3. Zero-thickness horizontal/vertical lines survive normalization with straight paths.
        let prep = DirectPagePrep {
            page_id: "P17".into(),
            ref_path: "ref.png".into(),
            ref_sha256: "abc".into(),
            bg_path: "bg.png".into(),
            bg_sha256: "def".into(),
            is_raw_image: true,
            canvas_color: Some("F8F6F1".into()),
            canvas: CanvasSpec {
                width_px: 1344.0,
                height_px: 756.0,
                width_in: 13.3333,
                height_in: 7.5,
            },
            ref_ruler: "ref-ruler.jpg".into(),
            bg_preview: None,
            ocr_lines: vec![],
            inputs_excerpt: Value::Null,
        };
        let mut author = json!({
            "texts": [{ "id": "t1", "text": "$300bn", "box": [616, 296, 114, 22], "size_pt": 12 }],
            "shapes": [
                { "id": "grid_400", "preset": "line", "box": [120, 295, 485, 0], "color": "none", "border_color": "E1DDD5", "border_pt": 0.8 },
                { "id": "divider_v", "preset": "line", "box": [830, 205, 0, 490], "color": "none", "border_color": "C8C3BA", "border_pt": 1.2 },
                { "id": "conn", "preset": "roundRect", "box": [365, 295, 615, 25], "color": "none", "border_color": "7A4B46", "border_pt": 2.0, "path": "M 0 20 C 180 20 430 5 615 5", "z": 1 },
                { "id": "pill", "preset": "roundRect", "box": [606, 288, 142, 36], "color": "F8F5EF", "border_color": "C8C3BA", "border_pt": 1.0, "z": 3 }
            ]
        });
        let spec = author_to_runtime_spec(Path::new("/tmp"), &prep, "p17", &mut author).unwrap();
        let shapes = spec["pages"][0]["native_shapes"].as_array().unwrap();
        let grid = shapes.iter().find(|s| s["id"] == "grid_400").unwrap();
        assert_eq!(grid["box"], json!([120.0, 295.0, 485.0, 1.0]));
        assert_eq!(grid["path"], "M 0.0 0.5 L 485.0 0.5");
        let div = shapes.iter().find(|s| s["id"] == "divider_v").unwrap();
        assert_eq!(div["box"], json!([830.0, 205.0, 1.0, 490.0]));
        assert_eq!(div["path"], "M 0.5 0.0 L 0.5 490.0");

        // 4. Opaque pill at z=3 shields label t1 from connector at z=1.
        let qa = run_deterministic_qa(&prep, &spec, &Value::Null);
        let hards = qa["hard_issues"].as_array().unwrap();
        assert!(
            !hards.iter().any(|i| i["code"] == "CONNECTOR_HITS_TEXT"),
            "opaque pill above connector must shield enclosed text: {qa}"
        );

        // 5. Negative-height upward line, color-only line, fill="none" priority, and path object.
        let mut line_author = json!({
            "texts": [{ "id": "t1", "text": "P17", "box": [20, 20, 40, 20], "size_pt": 12 }],
            "shapes": [
                { "id": "up_line", "preset": "line", "box": [188, 518, 352, -202], "color": "345A60", "border_pt": 3.2 },
                { "id": "curve_obj", "preset": "path", "box": [188, 316, 352, 202], "color": "345A60", "border_color": "345A60", "fill": "none", "path": { "closed": false, "points": [{"x": 0, "y": 202}, {"x": 352, "y": 0}] } },
                { "id": "fan", "preset": "path", "box": [188, 316, 352, 202], "color": "E8EFEF", "path": "M 0 202 L 352 0 L 352 202 Z" }
            ]
        });
        let line_spec =
            author_to_runtime_spec(Path::new("/tmp"), &prep, "p17", &mut line_author).unwrap();
        let lshapes = line_spec["pages"][0]["native_shapes"].as_array().unwrap();
        let up = lshapes.iter().find(|s| s["id"] == "up_line").unwrap();
        assert_eq!(up["box"], json!([188.0, 316.0, 352.0, 202.0]));
        assert_eq!(up["path"], "M 0.0 202.0 L 352.0 0.0");
        assert_eq!(up["color"], "none");
        assert_eq!(up["border_color"], "345A60");
        let cobj = lshapes.iter().find(|s| s["id"] == "curve_obj").unwrap();
        assert_eq!(cobj["path"], "M 0.0 202.0 L 352.0 0.0");
        assert_eq!(cobj["color"], "none");
        assert_eq!(cobj["border_color"], "345A60");
        let fan = lshapes.iter().find(|s| s["id"] == "fan").unwrap();
        assert_eq!(fan["color"], "E8EFEF");
    }
}
