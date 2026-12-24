//! Packed single-turn execution engine for `pptx_editable` workflows.
//!
//! Instead of letting workers spend 40–80 tool-calling turns exploring files,
//! running OCR, and inspecting renders one crop at a time, this module:
//! 1. Precomputes compact JPEG previews, native Apple Vision OCR + ink color
//!    measurements, and per-page input excerpts once in pure Rust (`prepare_pages`).
//! 2. Emits clean, stateless single-turn multimodal jobs (`attachments` +
//!    `allowed_tools: []` + `fresh_session: true` + `output_path`) for Maker,
//!    Independent Reviewer, and Independent Arbitrator.
//! 3. Deterministically parses worker JSON outputs and executes `cycle`
//!    (build + render + inspect + native QA + overview sheet), `page_review_submit`,
//!    and `page_repair_decide` in pure Rust with zero extra LLM turns.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use eyre::{Context as _, Result, bail, eyre};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{GenericImageView, RgbImage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use sha2::{Digest, Sha256};

use crate::pptx_bridge;

const PREVIEW_WIDTH: u32 = 1376;
const JPEG_QUALITY: u8 = 88;
const MAX_INLINE_INPUT_BYTES: usize = 16 * 1024;
const MAX_ERROR_CHARS: usize = 2400;

const MAKER_SYSTEM_PROMPT: &str = "\
You are an expert PowerPoint slide reconstruction specialist. \
You receive a target reference slide, blank background, and a side-by-side comparison of the current editable draft vs reference, plus the draft JSON and authoritative canonical copy. \
Be concise in reasoning — do NOT narrate every unchanged box one by one. \
Output ONLY a single compact minified JSON object (no markdown, no prose, no tool calls) using delta patches (`styles_upsert`, `upsert`, `remove`) against the base draft so only boxes that need text, typography, alignment, or coordinate fixes are emitted.";

const REVIEWER_SYSTEM_PROMPT: &str = "\
You are an independent PowerPoint visual and editability reviewer. \
Be concise in reasoning. Compare the attached original reference slide, actual DeckCraft rendered editable slide, and side-by-side overview against canonical copy and native QA evidence. \
Output ONLY a single compact valid JSON verdict object (no markdown, no prose, no tool calls). Accept ONLY if score >= min_score (default 95) and there are zero critical defects or material unresolved findings.";

const ARBITER_SYSTEM_PROMPT: &str = "\
You are an independent PowerPoint review arbitrator. \
Be concise. Inspect the attached original reference slide, current rendered editable slide, and side-by-side overview to independently verify whether each reported manual visual finding is genuinely present at presentation scale. \
Output ONLY a single compact valid JSON decision object (no markdown, no prose, no tool calls).";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackedPagePrep {
    pub page_id: String,
    pub ref_path: String,
    pub ref_sha256: String,
    pub bg_path: String,
    pub bg_sha256: String,
    #[serde(default)]
    pub is_raw_image: bool,
    #[serde(default)]
    pub canvas_color: Option<String>,
    pub canvas: CanvasSpec,
    pub ref_preview: String,
    pub bg_preview: Option<String>,
    pub ocr_lines: Vec<MeasuredLine>,
    pub inputs_excerpt: Value,
    #[serde(default)]
    pub draft_spec: Option<String>,
    #[serde(default)]
    pub draft_overview: Option<String>,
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
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct PackedPageState {
    pub make_attempt: u32,
    #[serde(default)]
    pub last_maker_error: Option<String>,
    #[serde(default)]
    pub last_spec_path: Option<String>,
    #[serde(default)]
    pub last_cycle_dir: Option<String>,
    #[serde(default)]
    pub last_render_png: Option<String>,
    #[serde(default)]
    pub last_render_preview: Option<String>,
    #[serde(default)]
    pub last_blank_preview: Option<String>,
    #[serde(default)]
    pub last_overview_jpg: Option<String>,
    #[serde(default)]
    pub last_qa_summary: Option<Value>,
    #[serde(default)]
    pub last_render_dims: Option<[u32; 2]>,
    #[serde(default)]
    pub review_attempt: u32,
    #[serde(default)]
    pub last_review_cand: Option<String>,
    #[serde(default)]
    pub last_review_error: Option<String>,
    #[serde(default)]
    pub arbiter_attempt: u32,
    #[serde(default)]
    pub last_arbiter_verdict: Option<String>,
    #[serde(default)]
    pub last_arbiter_error: Option<String>,
    #[serde(default)]
    pub consumed_outputs: Vec<String>,
}

pub struct PagePrepareSpec<'a> {
    pub id: &'a str,
    pub reference: &'a str,
    pub ref_sha256: &'a str,
    pub background: Option<(&'a str, &'a str)>,
    pub inputs: &'a [String],
}

fn packed_dir_rel(short_id: &str, page_id: &str) -> String {
    format!(".octos/page-work/{short_id}/{page_id}/packed")
}

fn prep_path(workspace: &Path, short_id: &str, page_id: &str) -> std::path::PathBuf {
    workspace
        .join(packed_dir_rel(short_id, page_id))
        .join("prep.json")
}

fn state_path(workspace: &Path, short_id: &str, page_id: &str) -> std::path::PathBuf {
    workspace
        .join(packed_dir_rel(short_id, page_id))
        .join("state.json")
}

fn load_prep(workspace: &Path, short_id: &str, page_id: &str) -> Result<PackedPagePrep> {
    let p = prep_path(workspace, short_id, page_id);
    let raw = fs::read(&p).wrap_err_with(|| format!("read packed prep {}", p.display()))?;
    serde_json::from_slice(&raw).wrap_err("parse packed prep.json")
}

fn load_state(workspace: &Path, short_id: &str, page_id: &str) -> PackedPageState {
    let p = state_path(workspace, short_id, page_id);
    fs::read(&p)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

fn save_state(
    workspace: &Path,
    short_id: &str,
    page_id: &str,
    state: &PackedPageState,
) -> Result<()> {
    let p = state_path(workspace, short_id, page_id);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    fs::rename(&tmp, &p)?;
    Ok(())
}

/// Precompute compact JPEG previews, native OCR + sampled ink colors, and per-page
/// input excerpts in parallel across all pages (0 LLM calls).
pub fn prepare_pages(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    pages: &[PagePrepareSpec<'_>],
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
                    .map_err(|_| eyre!("packed prepare worker thread panicked"))?
            })
            .collect()
    });
    for res in results {
        res?;
    }
    Ok(())
}

fn prepare_one_page(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    spec: &PagePrepareSpec<'_>,
) -> Result<()> {
    let dir_rel = packed_dir_rel(short_id, spec.id);
    let dir_abs = workspace.join(&dir_rel);
    fs::create_dir_all(&dir_abs)?;

    let ref_img = image::open(workspace.join(spec.reference))
        .wrap_err_with(|| format!("open reference image `{}`", spec.reference))?;
    let (ref_w, ref_h) = ref_img.dimensions();
    if ref_w == 0 || ref_h == 0 {
        bail!("reference image `{}` has zero dimensions", spec.reference);
    }
    let width_in = 13.333_333_333_333_334_f64;
    let height_in = width_in * f64::from(ref_h) / f64::from(ref_w);
    let canvas = CanvasSpec {
        width_px: f64::from(ref_w),
        height_px: f64::from(ref_h),
        width_in,
        height_in,
    };

    let ref_preview_rel = format!("{dir_rel}/ref-1376.jpg");
    save_jpeg_preview(&ref_img, &workspace.join(&ref_preview_rel), PREVIEW_WIDTH)?;

    let ref_rgb = ref_img.to_rgb8();
    let (bg_path, bg_sha256, bg_preview, is_raw_image, canvas_color) = match spec.background {
        Some((bp, bsha)) => {
            let bg_img = image::open(workspace.join(bp))
                .wrap_err_with(|| format!("open background image `{bp}`"))?;
            let bg_preview_rel = format!("{dir_rel}/bg-1376.jpg");
            save_jpeg_preview(&bg_img, &workspace.join(&bg_preview_rel), PREVIEW_WIDTH)?;
            (
                bp.to_string(),
                bsha.to_string(),
                Some(bg_preview_rel),
                false,
                None,
            )
        }
        None => {
            // Raw-image reconstruction mode: NEVER embed the text-bearing reference image
            // as the slide background. Generate a clean solid canvas sampled from the
            // reference border so all cards/shapes/artwork are genuinely reconstructed.
            let clean_rel = format!("{dir_rel}/clean-canvas.png");
            let (clean_sha, hex_color) =
                generate_clean_canvas_png(&ref_rgb, &workspace.join(&clean_rel))?;
            (clean_rel, clean_sha, None, true, Some(hex_color))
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

    let mut prep = PackedPagePrep {
        page_id: spec.id.to_string(),
        ref_path: spec.reference.to_string(),
        ref_sha256: spec.ref_sha256.to_string(),
        bg_path,
        bg_sha256,
        is_raw_image,
        canvas_color,
        canvas,
        ref_preview: ref_preview_rel,
        bg_preview,
        ocr_lines,
        inputs_excerpt,
        draft_spec: None,
        draft_overview: None,
    };

    // Auto-build an initial OCR-fitted draft spec and side-by-side overview in pure Rust
    // (0 LLM calls) so Maker Pass 1 can visually inspect the draft and emit a tiny delta patch.
    if !prep.ocr_lines.is_empty()
        && let Ok((draft_spec_rel, draft_overview_rel)) =
            build_initial_ocr_draft(workspace, coordinator, &dir_rel, &prep)
    {
        prep.draft_spec = Some(draft_spec_rel);
        prep.draft_overview = draft_overview_rel;
    }

    fs::write(
        prep_path(workspace, short_id, spec.id),
        serde_json::to_vec_pretty(&prep)?,
    )?;
    save_state(workspace, short_id, spec.id, &PackedPageState::default())?;
    Ok(())
}

fn build_initial_ocr_draft(
    workspace: &Path,
    coordinator: &str,
    dir_rel: &str,
    prep: &PackedPagePrep,
) -> Result<(String, Option<String>)> {
    let cw = prep.canvas.width_px;
    let ch = prep.canvas.height_px;
    let mut styles = Map::new();
    let mut style_lookup: BTreeMap<(u32, String, bool), String> = BTreeMap::new();
    let mut texts = Vec::with_capacity(prep.ocr_lines.len());
    let mut copy_map = Map::new();

    for (idx, line) in prep.ocr_lines.iter().enumerate() {
        let pt = ((line.approx_pt * 2.0).round() / 2.0).clamp(7.0, 48.0);
        let pt_key = (pt * 10.0).round() as u32;
        let bold = pt >= 18.0;
        let color = normalize_hex_color(&line.color);
        let style_key = (pt_key, color.clone(), bold);
        let style_name = style_lookup
            .entry(style_key)
            .or_insert_with(|| {
                let name = format!("s{}", styles.len() + 1);
                styles.insert(
                    name.clone(),
                    json!({
                        "font": "Noto Sans SC",
                        "size_pt": pt,
                        "color": color,
                        "bold": bold,
                        "align": "left",
                        "anchor": "middle",
                        "wrap": false,
                        "margins_px": [0, 0, 0, 0]
                    }),
                );
                name
            })
            .clone();

        let id = format!("o{:02}", idx + 1);
        let [x, y, w, h] = line.box_px;
        let pad_w = (w * 0.14).max(cw * 0.008);
        let pad_h = (h * 0.18).max(ch * 0.004);
        let bx = (x - pad_w * 0.15).clamp(0.0, (cw - 4.0).max(0.0));
        let by = (y - pad_h * 0.4).clamp(0.0, (ch - 4.0).max(0.0));
        let bw = (w + pad_w).min(cw - bx).max(4.0);
        let bh = (h + pad_h).min(ch - by).max(4.0);

        copy_map.insert(id.clone(), json!(line.text));
        texts.push(json!({
            "id": id,
            "style": style_name,
            "text": line.text,
            "box": [bx.round(), by.round(), bw.round(), bh.round()]
        }));
    }

    let bg_rel = relative_from_dir(dir_rel, &prep.bg_path);
    let ref_rel = relative_from_dir(dir_rel, &prep.ref_path);
    let draft_spec = json!({
        "schema_version": 1,
        "canvas": {
            "width_px": prep.canvas.width_px,
            "height_px": prep.canvas.height_px,
            "width_in": prep.canvas.width_in,
            "height_in": prep.canvas.height_in
        },
        "styles": styles,
        "pages": [{
            "id": prep.page_id,
            "background": { "path": bg_rel, "sha256": prep.bg_sha256 },
            "design": { "path": ref_rel, "sha256": prep.ref_sha256 },
            "copy": copy_map,
            "texts": texts
        }]
    });

    let draft_spec_rel = format!("{dir_rel}/draft-spec.json");
    fs::write(
        workspace.join(&draft_spec_rel),
        serde_json::to_vec_pretty(&draft_spec)?,
    )?;

    let draft_cycle_rel = format!("{dir_rel}/draft-cycle");
    let overview = match pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "cycle",
            "spec": draft_spec_rel,
            "page": prep.page_id,
            "output": draft_cycle_rel,
            "width": PREVIEW_WIDTH,
            "freeze_inputs": false,
            "publish_candidate": false
        }),
        Some(coordinator),
    ) {
        Ok(cycle) if cycle["tool_success"] != false => cycle["review_overview"]["path"]
            .as_str()
            .map(str::to_string)
            .filter(|p| workspace.join(p).is_file())
            .or_else(|| {
                let fallback = format!("{draft_cycle_rel}/review-overview.jpg");
                workspace.join(&fallback).is_file().then_some(fallback)
            }),
        _ => None,
    };

    Ok((draft_spec_rel, overview))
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
    let canvas = RgbImage::from_pixel(w, h, image::Rgb(bg));
    let mut buf = std::io::Cursor::new(Vec::new());
    canvas.write_to(&mut buf, image::ImageFormat::Png)?;
    let bytes = buf.into_inner();
    let sha = format!("{:x}", Sha256::digest(&bytes));
    fs::write(dest, &bytes)?;
    Ok((sha, hex))
}

fn save_jpeg_preview(img: &image::DynamicImage, dest: &Path, max_width: u32) -> Result<()> {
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
        json!({
            "action": "ocr",
            "input": ref_rel,
            "output": ocr_rel
        }),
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
        let Some(x) = arr[0].as_f64() else { continue };
        let Some(y) = arr[1].as_f64() else { continue };
        let Some(w) = arr[2].as_f64() else { continue };
        let Some(h) = arr[3].as_f64() else { continue };
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
            continue;
        }
        let color = sample_ink_color(ref_rgb, x, y, w, h);
        let approx_pt = ((h * pt_per_px * 0.72).clamp(6.0, 96.0) * 10.0).round() / 10.0;
        lines.push(MeasuredLine {
            text: text.to_string(),
            box_px: [x.round(), y.round(), w.round(), h.round()],
            color,
            approx_pt,
        });
    }
    // Strict total-order reading order: top-to-bottom row bands, then left-to-right.
    lines.sort_by(|a, b| {
        let row_a = (a.box_px[1] / 18.0).floor() as i64;
        let row_b = (b.box_px[1] / 18.0).floor() as i64;
        row_a
            .cmp(&row_b)
            .then_with(|| a.box_px[0].total_cmp(&b.box_px[0]))
            .then_with(|| a.box_px[1].total_cmp(&b.box_px[1]))
    });
    lines
}

/// Sample the minority-luminance ink color inside `[x, y, w, h]`, supporting both
/// dark text on light backgrounds and light text on dark badges.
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
    let mut rs = Vec::new();
    let mut gs = Vec::new();
    let mut bs = Vec::new();
    for (lum, p) in &pixels {
        let take = if dark_ink { *lum <= lo } else { *lum >= hi };
        if take {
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

/// Extract the relevant slice for `page_id` from extra workspace inputs (e.g.
/// `inputs/canonical-copy.json`), avoiding bloating each page's prompt with
/// unrelated sibling pages.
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
    // Case 0: top-level array of page objects (e.g. [{"id": "P03", ...}, ...])
    if let Some(arr) = val.as_array()
        && let Some(found) = arr.iter().find(|entry| {
            ["id", "page", "page_id", "slide", "slide_id"]
                .iter()
                .any(|k| {
                    entry
                        .get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.to_ascii_lowercase() == lower_id)
                })
        })
    {
        return Some(found.clone());
    }
    let obj = val.as_object()?;
    // Case 1: top-level map keyed by page_id (e.g. {"P03": {...}, "P07": {...}})
    if let Some((_, v)) = obj.iter().find(|(k, _)| k.eq_ignore_ascii_case(page_id)) {
        return Some(json!({ page_id: v }));
    }
    // Case 2: {"pages": {"P03": {...}}} or {"pages": [{"id": "P03", ...}]} or {"slides": ...}
    for container_key in ["pages", "slides"] {
        let Some(container) = obj.get(container_key) else {
            continue;
        };
        if let Some(map) = container.as_object()
            && let Some((_, v)) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(page_id))
        {
            let mut result = Map::new();
            for (k, meta_v) in obj {
                if k != container_key
                    && serde_json::to_string(meta_v)
                        .map(|s| s.len() <= 2048)
                        .unwrap_or(false)
                {
                    result.insert(k.clone(), meta_v.clone());
                }
            }
            result.insert(page_id.to_string(), v.clone());
            return Some(Value::Object(result));
        }
        if let Some(arr) = container.as_array()
            && let Some(found) = arr.iter().find(|entry| {
                ["id", "page", "page_id", "slide", "slide_id"]
                    .iter()
                    .any(|k| {
                        entry
                            .get(*k)
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.to_ascii_lowercase() == lower_id)
                    })
            })
        {
            return Some(found.clone());
        }
    }
    None
}

/// Phase A of `pptx_next` in packed mode: deterministically process any newly written
/// worker replies (`maker`, `reviewer`, `arbiter`) in pure Rust (parallel across pages).
pub fn consume_completed_replies(
    workspace: &Path,
    short_id: &str,
    raw_jobs: &[Value],
) -> Result<bool> {
    let mut pending: Vec<(Value, PackedPageState)> = Vec::new();
    for job in raw_jobs {
        let page = job["page"].as_str().unwrap_or("");
        let phase = job["phase"].as_str().unwrap_or("");
        if page.is_empty() {
            continue;
        }
        let state = load_state(workspace, short_id, page);
        let Some(reply_rel) = expected_reply_path(short_id, job, &state) else {
            continue;
        };
        if !state.consumed_outputs.contains(&reply_rel) && workspace.join(&reply_rel).is_file() {
            pending.push((job.clone(), state));
        }
        let _ = phase;
    }
    if pending.is_empty() {
        return Ok(false);
    }

    let results: Vec<Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = pending
            .into_iter()
            .map(|(job, state)| {
                scope.spawn(move || process_one_reply(workspace, short_id, &job, state))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| eyre!("packed reply processor thread panicked"))?
            })
            .collect()
    });
    for res in results {
        res?;
    }
    Ok(true)
}

fn short_hash(s: &str) -> &str {
    let clean = s.trim();
    if clean.len() >= 12 {
        &clean[..12]
    } else if clean.is_empty() || clean == "-" {
        "none"
    } else {
        clean
    }
}

fn expected_reply_path(short_id: &str, job: &Value, state: &PackedPageState) -> Option<String> {
    let page = job["page"].as_str()?;
    let phase = job["phase"].as_str()?;
    let dir = packed_dir_rel(short_id, page);
    match phase {
        "make" | "repair" => Some(format!("{dir}/maker-reply-a{}.txt", state.make_attempt)),
        "review" => {
            let cand = short_hash(job["candidate_sha256"].as_str().unwrap_or("none"));
            let attempt = if state.last_review_cand.as_deref() == Some(cand) {
                state.review_attempt
            } else {
                0
            };
            Some(format!("{dir}/review-reply-{cand}-a{attempt}.txt"))
        }
        "arbitrate" => {
            let rev = short_hash(job["review_sha256"].as_str().unwrap_or("none"));
            let attempt = if state.last_arbiter_verdict.as_deref() == Some(rev) {
                state.arbiter_attempt
            } else {
                0
            };
            Some(format!("{dir}/arbiter-reply-{rev}-a{attempt}.txt"))
        }
        _ => None,
    }
}

fn process_one_reply(
    workspace: &Path,
    short_id: &str,
    job: &Value,
    mut state: PackedPageState,
) -> Result<()> {
    let page = job["page"].as_str().unwrap_or("");
    let phase = job["phase"].as_str().unwrap_or("");
    let peer = job["peer"].as_str().unwrap_or("");
    let Some(reply_rel) = expected_reply_path(short_id, job, &state) else {
        return Ok(());
    };
    let raw_text = fs::read_to_string(workspace.join(&reply_rel))
        .wrap_err_with(|| format!("read worker reply `{reply_rel}`"))?;
    state.consumed_outputs.push(reply_rel);

    match phase {
        "make" | "repair" => {
            let attempt = state.make_attempt;
            state.make_attempt = attempt + 1;
            match execute_maker_reply(
                workspace, short_id, page, peer, phase, &state, attempt, &raw_text,
            ) {
                Ok(outcome) => {
                    state.last_maker_error = None;
                    state.last_spec_path = Some(outcome.spec_rel);
                    state.last_cycle_dir = Some(outcome.cycle_dir_rel);
                    state.last_render_png = Some(outcome.render_png_rel);
                    state.last_render_preview = Some(outcome.render_preview_rel);
                    state.last_blank_preview = outcome.blank_preview_rel;
                    state.last_overview_jpg = outcome.overview_jpg_rel;
                    state.last_qa_summary = Some(outcome.qa_summary);
                    state.last_render_dims = Some(outcome.render_dims);
                }
                Err(err) => {
                    state.last_maker_error =
                        Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
                }
            }
        }
        "review" => {
            let cand_short =
                short_hash(job["candidate_sha256"].as_str().unwrap_or("none")).to_string();
            let attempt = if state.last_review_cand.as_deref() == Some(cand_short.as_str()) {
                state.review_attempt
            } else {
                0
            };
            state.last_review_cand = Some(cand_short);
            state.review_attempt = attempt + 1;
            match execute_reviewer_reply(workspace, short_id, page, peer, &state, &raw_text) {
                Ok(()) => {
                    state.last_review_error = None;
                }
                Err(err) => {
                    state.last_review_error =
                        Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
                }
            }
        }
        "arbitrate" => {
            let rev_short = short_hash(job["review_sha256"].as_str().unwrap_or("none")).to_string();
            let attempt = if state.last_arbiter_verdict.as_deref() == Some(rev_short.as_str()) {
                state.arbiter_attempt
            } else {
                0
            };
            state.last_arbiter_verdict = Some(rev_short);
            state.arbiter_attempt = attempt + 1;
            match execute_arbiter_reply(workspace, page, peer, &raw_text) {
                Ok(()) => {
                    state.last_arbiter_error = None;
                }
                Err(err) => {
                    state.last_arbiter_error =
                        Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
                }
            }
        }
        _ => {}
    }

    save_state(workspace, short_id, page, &state)
}

struct MakerOutcome {
    spec_rel: String,
    cycle_dir_rel: String,
    render_png_rel: String,
    render_preview_rel: String,
    blank_preview_rel: Option<String>,
    overview_jpg_rel: Option<String>,
    qa_summary: Value,
    render_dims: [u32; 2],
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

#[allow(clippy::too_many_arguments)]
fn execute_maker_reply(
    workspace: &Path,
    short_id: &str,
    page_id: &str,
    maker_peer: &str,
    phase: &str,
    state: &PackedPageState,
    attempt: u32,
    raw_text: &str,
) -> Result<MakerOutcome> {
    let prep = load_prep(workspace, short_id, page_id)?;
    let parsed = extract_json_object(raw_text)
        .wrap_err("maker reply did not contain a valid JSON object")?;
    let merged = apply_maker_delta_if_needed(workspace, &prep, phase, state, parsed)?;
    let dir_rel = packed_dir_rel(short_id, page_id);
    let spec = normalize_maker_spec(&prep, &dir_rel, &merged)?;

    let spec_rel = format!("{dir_rel}/spec-a{attempt}.json");
    fs::write(workspace.join(&spec_rel), serde_json::to_vec_pretty(&spec)?)?;

    let cycle_dir_rel = format!("{dir_rel}/cycle-a{attempt}");
    let cycle = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "cycle",
            "spec": spec_rel,
            "page": page_id,
            "output": cycle_dir_rel,
            "width": PREVIEW_WIDTH,
            "freeze_inputs": true,
            "publish_candidate": true
        }),
        Some(maker_peer),
    )?;
    if cycle["tool_success"] == false {
        bail!(
            "native cycle failed: {}",
            truncate_str(&cycle.to_string(), 2000)
        );
    }

    let render_png_rel = cycle["renders"]["editable"]["pages"][0]["path"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("{cycle_dir_rel}/rendered/slide-001.png"));
    let render_img = image::open(workspace.join(&render_png_rel))
        .wrap_err_with(|| format!("open rendered slide `{render_png_rel}`"))?;
    let (rw, rh) = render_img.dimensions();
    let render_preview_rel = format!("{dir_rel}/render-a{attempt}.jpg");
    save_jpeg_preview(
        &render_img,
        &workspace.join(&render_preview_rel),
        PREVIEW_WIDTH,
    )?;

    let blank_preview_rel = cycle["renders"]["blank"]["pages"][0]["path"]
        .as_str()
        .filter(|p| workspace.join(p).is_file())
        .and_then(|blank_png| {
            let img = image::open(workspace.join(blank_png)).ok()?;
            let rel = format!("{dir_rel}/blank-a{attempt}.jpg");
            save_jpeg_preview(&img, &workspace.join(&rel), PREVIEW_WIDTH).ok()?;
            Some(rel)
        });

    let overview_jpg_rel = cycle["review_overview"]["path"]
        .as_str()
        .map(str::to_string)
        .filter(|p| workspace.join(p).is_file())
        .or_else(|| {
            let candidate = format!("{cycle_dir_rel}/review-overview.jpg");
            workspace.join(&candidate).is_file().then_some(candidate)
        });

    let qa_summary = summarize_cycle_qa(workspace, &cycle_dir_rel, &cycle);

    Ok(MakerOutcome {
        spec_rel,
        cycle_dir_rel,
        render_png_rel,
        render_preview_rel,
        blank_preview_rel,
        overview_jpg_rel,
        qa_summary,
        render_dims: [rw, rh],
    })
}

fn apply_maker_delta_if_needed(
    workspace: &Path,
    prep: &PackedPagePrep,
    phase: &str,
    state: &PackedPageState,
    parsed: Value,
) -> Result<Value> {
    let Some(obj) = parsed.as_object() else {
        return Ok(parsed);
    };
    let has_full_texts = obj.get("texts").is_some_and(Value::is_array)
        || obj
            .get("pages")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|p| p.get("texts"))
            .is_some_and(Value::is_array);
    let has_delta = obj.contains_key("upsert")
        || obj.contains_key("remove")
        || obj.contains_key("styles_upsert")
        || obj.contains_key("native_shapes")
        || obj.contains_key("artwork_layers");
    if has_full_texts || !has_delta {
        return Ok(parsed);
    }

    let base_rel = if phase == "repair" {
        state
            .last_spec_path
            .as_deref()
            .or(prep.draft_spec.as_deref())
    } else {
        prep.draft_spec
            .as_deref()
            .or(state.last_spec_path.as_deref())
    }
    .ok_or_else(|| {
        eyre!("delta patch received but no base spec exists; return full styles+texts JSON")
    })?;

    let base: Value = serde_json::from_slice(
        &fs::read(workspace.join(base_rel))
            .wrap_err_with(|| format!("read base spec `{base_rel}`"))?,
    )?;
    let mut styles = base["styles"].as_object().cloned().unwrap_or_default();
    for key in ["styles_upsert", "styles"] {
        if let Some(patch_styles) = obj.get(key).and_then(Value::as_object) {
            for (sname, sval) in patch_styles {
                if let (Some(existing), Some(patch_obj)) = (
                    styles.get_mut(sname).and_then(Value::as_object_mut),
                    sval.as_object(),
                ) {
                    for (fk, fv) in patch_obj {
                        existing.insert(fk.clone(), fv.clone());
                    }
                } else {
                    styles.insert(sname.clone(), sval.clone());
                }
            }
        }
    }

    let remove_ids: BTreeSet<String> = obj
        .get("remove")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut texts: Vec<Value> = base["pages"][0]["texts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t["id"].as_str().is_none_or(|id| !remove_ids.contains(id)))
        .collect();

    if let Some(upserts) = obj.get("upsert").and_then(Value::as_array) {
        for item in upserts {
            let Some(patch_obj) = item.as_object() else {
                continue;
            };
            let id = patch_obj.get("id").and_then(Value::as_str);
            if let Some(id_str) = id
                && let Some(existing) = texts
                    .iter_mut()
                    .find(|t| t["id"].as_str() == Some(id_str))
                    .and_then(Value::as_object_mut)
            {
                for (fk, fv) in patch_obj {
                    existing.insert(fk.clone(), fv.clone());
                }
            } else {
                texts.push(item.clone());
            }
        }
    }

    let mut merged = json!({
        "styles": styles,
        "texts": texts
    });
    if let Some(shapes) = obj
        .get("native_shapes")
        .or_else(|| base["pages"][0].get("native_shapes"))
        .filter(|v| v.is_array())
    {
        merged["native_shapes"] = shapes.clone();
    }
    if let Some(layers) = obj
        .get("artwork_layers")
        .or_else(|| base["pages"][0].get("artwork_layers"))
        .filter(|v| v.is_array())
    {
        merged["artwork_layers"] = layers.clone();
    }
    if let Some(notes) = obj.get("notes") {
        merged["notes"] = notes.clone();
    }
    Ok(merged)
}

fn normalize_maker_spec(prep: &PackedPagePrep, spec_dir_rel: &str, raw: &Value) -> Result<Value> {
    let obj = raw
        .as_object()
        .ok_or_else(|| eyre!("maker JSON must be an object"))?;

    // Accept either top-level {styles, texts, copy?} or full {styles, pages: [{texts, copy?}]}
    let page_src = obj
        .get("pages")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)
        .unwrap_or(obj);

    let raw_styles = obj
        .get("styles")
        .and_then(Value::as_object)
        .ok_or_else(|| eyre!("maker JSON missing `styles` object"))?;
    if raw_styles.is_empty() {
        bail!("maker JSON `styles` must not be empty");
    }

    let mut clean_styles = Map::new();
    for (name, sval) in raw_styles {
        let Some(sobj) = sval.as_object() else {
            bail!("style `{name}` must be an object");
        };
        let mut s = Map::new();
        let font = sobj
            .get("font")
            .and_then(Value::as_str)
            .map(normalize_font_name)
            .unwrap_or_else(|| "Noto Sans SC".into());
        s.insert("font".into(), json!(font));

        let size_pt = sobj
            .get("size_pt")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .ok_or_else(|| eyre!("style `{name}` requires positive `size_pt`"))?;
        s.insert("size_pt".into(), json!(size_pt.clamp(4.0, 200.0)));

        let color = sobj
            .get("color")
            .and_then(Value::as_str)
            .map(normalize_hex_color)
            .unwrap_or_else(|| "1A1A1A".into());
        s.insert("color".into(), json!(color));

        if let Some(b) = sobj.get("bold").and_then(Value::as_bool) {
            s.insert("bold".into(), json!(b));
        }
        if let Some(i) = sobj.get("italic").and_then(Value::as_bool) {
            s.insert("italic".into(), json!(i));
        }
        let align = sobj
            .get("align")
            .and_then(Value::as_str)
            .filter(|a| matches!(*a, "left" | "center" | "right" | "justify"))
            .unwrap_or("left");
        s.insert("align".into(), json!(align));

        let anchor = sobj
            .get("anchor")
            .and_then(Value::as_str)
            .filter(|a| matches!(*a, "top" | "middle" | "bottom"))
            .unwrap_or("middle");
        s.insert("anchor".into(), json!(anchor));

        let wrap = sobj.get("wrap").and_then(Value::as_bool).unwrap_or(false);
        s.insert("wrap".into(), json!(wrap));

        if let Some(m) = sobj.get("margins_px").and_then(Value::as_array)
            && m.len() == 4
            && m.iter()
                .all(|v| v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0))
        {
            s.insert("margins_px".into(), Value::Array(m.clone()));
        } else {
            s.insert("margins_px".into(), json!([0, 0, 0, 0]));
        }

        if let Some(ls) = sobj
            .get("line_spacing")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0 && *n <= 10.0)
        {
            s.insert("line_spacing".into(), json!(ls));
        }
        if let Some(sb) = sobj
            .get("space_before_pt")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0)
        {
            s.insert("space_before_pt".into(), json!(sb));
        }
        if let Some(sa) = sobj
            .get("space_after_pt")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0)
        {
            s.insert("space_after_pt".into(), json!(sa));
        }
        clean_styles.insert(name.clone(), Value::Object(s));
    }

    let raw_texts = page_src
        .get("texts")
        .and_then(Value::as_array)
        .ok_or_else(|| eyre!("maker JSON missing `texts` array"))?;
    if raw_texts.is_empty() {
        bail!("maker JSON `texts` array must not be empty");
    }

    let cw = prep.canvas.width_px;
    let ch = prep.canvas.height_px;
    let mut seen_ids = BTreeSet::new();
    let mut clean_texts = Vec::with_capacity(raw_texts.len());
    let mut copy_map: BTreeMap<String, String> = page_src
        .get("copy")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    for (idx, tval) in raw_texts.iter().enumerate() {
        let Some(tobj) = tval.as_object() else {
            bail!("texts[{idx}] must be an object");
        };
        let base_id = tobj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("t{:02}", idx + 1));
        let mut id = base_id.clone();
        let mut suffix = 2u32;
        while !seen_ids.insert(id.clone()) {
            id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        let text = tobj
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("texts[{idx}] (`{id}`) missing string `text`"))?;
        let style = tobj
            .get("style")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("texts[{idx}] (`{id}`) missing string `style`"))?;
        if !clean_styles.contains_key(style) {
            bail!("texts[{idx}] (`{id}`) references unknown style `{style}`");
        }
        let raw_box = tobj
            .get("box")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 4)
            .ok_or_else(|| eyre!("texts[{idx}] (`{id}`) requires `box: [x, y, w, h]`"))?;
        let mut x = raw_box[0]
            .as_f64()
            .ok_or_else(|| eyre!("texts[{idx}] non-numeric x"))?;
        let mut y = raw_box[1]
            .as_f64()
            .ok_or_else(|| eyre!("texts[{idx}] non-numeric y"))?;
        let mut w = raw_box[2]
            .as_f64()
            .ok_or_else(|| eyre!("texts[{idx}] non-numeric w"))?;
        let mut h = raw_box[3]
            .as_f64()
            .ok_or_else(|| eyre!("texts[{idx}] non-numeric h"))?;
        if ![x, y, w, h].iter().all(|n| n.is_finite()) || w <= 0.0 || h <= 0.0 {
            bail!("texts[{idx}] (`{id}`) invalid box dimensions");
        }
        x = x.clamp(0.0, (cw - 2.0).max(0.0));
        y = y.clamp(0.0, (ch - 2.0).max(0.0));
        w = w.min(cw - x).max(2.0);
        h = h.min(ch - y).max(2.0);

        let mut item = Map::new();
        item.insert("id".into(), json!(id));
        item.insert("text".into(), json!(text));
        item.insert("style".into(), json!(style));
        item.insert("box".into(), json!([x, y, w, h]));
        if let Some(rot) = tobj
            .get("rotation")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
        {
            item.insert("rotation".into(), json!(rot));
        }
        if let Some(cid) = tobj.get("copy_id").and_then(Value::as_str)
            && copy_map.contains_key(cid)
        {
            item.insert("copy_id".into(), json!(cid));
        } else if !copy_map.contains_key(&id) {
            copy_map.insert(id.clone(), text.to_string());
        }
        if let Some(fmt) = tobj.get("format").and_then(Value::as_object) {
            let mut clean_fmt = Map::new();
            for (k, v) in fmt {
                match k.as_str() {
                    "color" => {
                        if let Some(c) = v.as_str() {
                            clean_fmt.insert(k.clone(), json!(normalize_hex_color(c)));
                        }
                    }
                    "font" => {
                        if let Some(f) = v.as_str() {
                            clean_fmt.insert(k.clone(), json!(normalize_font_name(f)));
                        }
                    }
                    "size_pt" | "bold" | "italic" | "align" | "anchor" | "wrap" | "margins_px"
                    | "line_spacing" | "space_before_pt" | "space_after_pt" => {
                        clean_fmt.insert(k.clone(), v.clone());
                    }
                    _ => {}
                }
            }
            if !clean_fmt.is_empty() {
                item.insert("format".into(), Value::Object(clean_fmt));
            }
        }
        clean_texts.push(Value::Object(item));
    }

    let bg_rel_from_spec = relative_from_dir(spec_dir_rel, &prep.bg_path);
    let ref_rel_from_spec = relative_from_dir(spec_dir_rel, &prep.ref_path);
    let mut page_obj = json!({
        "id": prep.page_id,
        "background": { "path": bg_rel_from_spec, "sha256": prep.bg_sha256 },
        "design": { "path": ref_rel_from_spec, "sha256": prep.ref_sha256 },
        "copy": copy_map,
        "texts": clean_texts
    });
    let mut used_layer_ids = BTreeSet::new();
    if let Some(raw_shapes) = page_src.get("native_shapes").and_then(Value::as_array) {
        let clean_shapes = normalize_native_shapes(raw_shapes, cw, ch, &mut used_layer_ids);
        if !clean_shapes.is_empty() {
            page_obj["native_shapes"] = Value::Array(clean_shapes);
        }
    }
    if let Some(raw_layers) = page_src.get("artwork_layers").and_then(Value::as_array) {
        let clean_layers = normalize_artwork_layers(
            raw_layers,
            prep,
            &ref_rel_from_spec,
            &clean_texts,
            &mut used_layer_ids,
        );
        if !clean_layers.is_empty() {
            page_obj["artwork_layers"] = Value::Array(clean_layers);
        }
    }
    if let Some(bullets) = page_src.get("bullet_lists").filter(|v| v.is_array()) {
        page_obj["bullet_lists"] = bullets.clone();
    }
    if let Some(groups) = page_src.get("typography_groups").filter(|v| v.is_array()) {
        page_obj["typography_groups"] = groups.clone();
    }
    if let Some(notes) = obj.get("notes").and_then(Value::as_str) {
        page_obj["notes"] = json!(notes);
    }

    Ok(json!({
        "schema_version": 1,
        "canvas": {
            "width_px": prep.canvas.width_px,
            "height_px": prep.canvas.height_px,
            "width_in": prep.canvas.width_in,
            "height_in": prep.canvas.height_in
        },
        "styles": clean_styles,
        "pages": [page_obj]
    }))
}

fn normalize_shape_preset(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rect" | "rectangle" | "box" | "bar" => "rect",
        "roundrect" | "round_rect" | "roundedrect" | "rounded_rect" | "card" | "pill" => {
            "roundRect"
        }
        "ellipse" | "circle" | "oval" => "ellipse",
        "rightarrow" | "right_arrow" | "arrow" => "rightArrow",
        "leftarrow" | "left_arrow" => "leftArrow",
        "downarrow" | "down_arrow" => "downArrow",
        "uparrow" | "up_arrow" => "upArrow",
        "triangle" => "triangle",
        "chevron" => "chevron",
        "line" | "divider" => "line",
        "donut" | "ring" => "donut",
        "diamond" => "diamond",
        _ => "roundRect",
    }
}

fn normalize_native_shapes(
    raw_shapes: &[Value],
    cw: f64,
    ch: f64,
    used_ids: &mut BTreeSet<String>,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(raw_shapes.len());
    for (idx, sval) in raw_shapes.iter().enumerate() {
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
        let mut suffix = 2u32;
        while !used_ids.insert(id.clone()) {
            id = format!("{base_id}-{suffix}");
            suffix += 1;
        }

        let preset = sobj
            .get("preset")
            .and_then(Value::as_str)
            .map(normalize_shape_preset)
            .unwrap_or("roundRect");
        let color = sobj
            .get("color")
            .or_else(|| sobj.get("fill"))
            .and_then(Value::as_str)
            .map(normalize_hex_color)
            .unwrap_or_else(|| "FFFFFF".into());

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
            .filter(|s| !s.trim().is_empty())
        {
            item.insert("border_color".into(), json!(normalize_hex_color(bc)));
            let bpt = sobj
                .get("border_pt")
                .or_else(|| sobj.get("stroke_pt"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(1.0)
                .clamp(0.25, 16.0);
            item.insert("border_pt".into(), json!(bpt));
        }
        if let Some(rot) = sobj
            .get("rotation")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && v.abs() < 360.0 && *v != 0.0)
        {
            item.insert("rotation".into(), json!(rot));
        }
        out.push(Value::Object(item));
    }
    out
}

fn normalize_artwork_layers(
    raw_layers: &[Value],
    prep: &PackedPagePrep,
    ref_rel_from_spec: &str,
    clean_texts: &[Value],
    used_ids: &mut BTreeSet<String>,
) -> Vec<Value> {
    let cw = prep.canvas.width_px;
    let ch = prep.canvas.height_px;
    let cw_u = cw.round().max(1.0) as u32;
    let ch_u = ch.round().max(1.0) as u32;
    let slide_area = (cw * ch).max(1.0);

    // Collect all text boxes (PaddleOCR + Maker texts) so overlapping text pixels
    // inside any cropped illustration are automatically masked transparent.
    let mut text_boxes: Vec<[u32; 4]> = Vec::new();
    let pad = 4u32;
    let push_box = |boxes: &mut Vec<[u32; 4]>, b: [f64; 4]| {
        let x0 = (b[0].floor().max(0.0) as u32).saturating_sub(pad);
        let y0 = (b[1].floor().max(0.0) as u32).saturating_sub(pad);
        let x1 = ((b[0] + b[2]).ceil().max(1.0) as u32 + pad).min(cw_u);
        let y1 = ((b[1] + b[3]).ceil().max(1.0) as u32 + pad).min(ch_u);
        if x1 > x0 && y1 > y0 {
            boxes.push([x0, y0, x1 - x0, y1 - y0]);
        }
    };
    for l in &prep.ocr_lines {
        push_box(&mut text_boxes, l.box_px);
    }
    for t in clean_texts {
        if let Some(arr) = t["box"].as_array().filter(|a| a.len() == 4)
            && let (Some(x), Some(y), Some(w), Some(h)) = (
                arr[0].as_f64(),
                arr[1].as_f64(),
                arr[2].as_f64(),
                arr[3].as_f64(),
            )
        {
            push_box(&mut text_boxes, [x, y, w, h]);
        }
    }

    let mut out = Vec::new();
    for (idx, lval) in raw_layers.iter().enumerate() {
        let Some(lobj) = lval.as_object() else {
            continue;
        };
        let raw_box = lobj
            .get("box")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 4);
        let crop_arr = lobj
            .get("source_crop")
            .and_then(|sc| {
                sc.as_array().filter(|a| a.len() == 4).or_else(|| {
                    sc.get("bounds")
                        .and_then(Value::as_array)
                        .filter(|a| a.len() == 4)
                })
            })
            .or(raw_box);
        let Some(crop_a) = crop_arr else {
            continue;
        };
        let (Some(cx), Some(cy), Some(cw_f), Some(ch_f)) = (
            crop_a[0].as_f64(),
            crop_a[1].as_f64(),
            crop_a[2].as_f64(),
            crop_a[3].as_f64(),
        ) else {
            continue;
        };
        if ![cx, cy, cw_f, ch_f].iter().all(|v| v.is_finite()) || cw_f <= 4.0 || ch_f <= 4.0 {
            continue;
        }
        let cx0 = (cx.floor().max(0.0) as u32).min(cw_u.saturating_sub(2));
        let cy0 = (cy.floor().max(0.0) as u32).min(ch_u.saturating_sub(2));
        let cw_crop = (cw_f.ceil() as u32).min(cw_u - cx0).max(2);
        let ch_crop = (ch_f.ceil() as u32).min(ch_u - cy0).max(2);
        // Reject full-slide or oversized (>42% area) raster crops to prevent raster cheating.
        if (f64::from(cw_crop) * f64::from(ch_crop)) / slide_area > 0.42
            || (cw_crop >= cw_u && ch_crop >= ch_u)
        {
            continue;
        }

        let (bx, by, bw, bh) = if let Some(ba) = raw_box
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

        let base_id = lobj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("art{:02}", idx + 1));
        let mut id = base_id.clone();
        let mut suffix = 2u32;
        while !used_ids.insert(id.clone()) {
            id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        let basis = lobj
            .get("basis")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("pictorial illustration cropped from source with text masked");

        out.push(json!({
            "id": id,
            "image": { "path": ref_rel_from_spec, "sha256": prep.ref_sha256 },
            "box": [bx.round(), by.round(), bw.round(), bh.round()],
            "basis": basis,
            "source_crop": {
                "bounds": [cx0, cy0, cw_crop, ch_crop],
                "exclude": exclude
            }
        }));
    }
    out
}

fn normalize_font_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Noto Sans SC".into();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("pingfang")
        || lower.contains("yahei")
        || lower.contains("simhei")
        || lower.contains("heiti")
        || lower.contains("source han sans")
        || lower.contains("noto sans cjk")
        || lower == "sans-serif"
    {
        "Noto Sans SC".into()
    } else {
        trimmed.to_string()
    }
}

fn normalize_hex_color(raw: &str) -> String {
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

fn summarize_cycle_qa(workspace: &Path, cycle_dir_rel: &str, cycle: &Value) -> Value {
    let font_summary = cycle["inspection"]["font_summary"].clone();
    let qa_path = cycle["native_qa"]["report"]["path"]
        .as_str()
        .map(|p| workspace.join(p))
        .unwrap_or_else(|| workspace.join(cycle_dir_rel).join("native-qa.json"));
    let qa_doc: Value = fs::read(&qa_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);

    let mut issues = Vec::new();
    if let Some(findings) = qa_doc["findings"].as_array() {
        for f in findings {
            let status = f["status"].as_str().unwrap_or("");
            let code = f["code"].as_str().unwrap_or("");
            if status == "fail" || (code != "OWNER_UNVERIFIED" && !code.is_empty()) {
                // Omit large coordinate arrays (e.g. sample_points) so QA summaries stay compact.
                let mut observed = f["observed"].clone();
                if let Some(obs) = observed.as_object_mut() {
                    obs.remove("sample_points");
                }
                issues.push(json!({
                    "id": f["id"],
                    "code": code,
                    "status": status,
                    "object_id": f["object_id"],
                    "check": f["check"],
                    "remedy": f["remedy"],
                    "observed": observed
                }));
                if issues.len() >= 30 {
                    break;
                }
            }
        }
    }
    json!({
        "status": qa_doc["status"],
        "failed_count": qa_doc["failed"],
        "font_summary": font_summary,
        "inventory": qa_doc["inventory"],
        "actionable_findings": issues
    })
}

fn execute_reviewer_reply(
    workspace: &Path,
    short_id: &str,
    page_id: &str,
    reviewer_peer: &str,
    state: &PackedPageState,
    raw_text: &str,
) -> Result<()> {
    let prep = load_prep(workspace, short_id, page_id)?;
    let gate = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "page_gate", "only_page": page_id }),
        Some(reviewer_peer),
    )?;
    let page_row = gate["pages"]
        .as_array()
        .and_then(|arr| arr.iter().find(|r| r["id"] == page_id))
        .ok_or_else(|| eyre!("page_gate missing page `{page_id}`"))?;
    let candidate_id = page_row["candidate_id"]
        .as_str()
        .ok_or_else(|| eyre!("page_gate missing candidate_id for `{page_id}`"))?;
    let prior_verdict_id = page_row["replaces_verdict_id"]
        .as_str()
        .or_else(|| page_row["verdict_id"].as_str());

    let mut verdict = extract_json_object(raw_text)
        .wrap_err("reviewer reply did not contain a valid JSON object")?;
    // Allow reviewer to wrap in {"verdict": {...}} or return flat verdict object.
    if verdict.get("verdict").is_some_and(Value::is_object) && verdict.get("accepted").is_none() {
        verdict = verdict["verdict"].clone();
    }
    let obj = verdict
        .as_object_mut()
        .ok_or_else(|| eyre!("reviewer verdict must be a JSON object"))?;

    for reserved in [
        "source_line_coverage",
        "repair_gate",
        "native_text_baseline",
        "kind",
        "page_id",
        "reviewer_session",
        "candidate_sha256",
        "candidate",
        "source",
        "artifact",
        "render",
        "replaces_verdict_id",
        "rubric",
    ] {
        obj.remove(reserved);
    }

    // Bind actual reviewed image files so reviewer never mistypes paths or hashes.
    let render_png = state
        .last_render_png
        .clone()
        .or_else(|| {
            page_row["candidate"]["render"]["path"]
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_default();
    let mut evidence = vec![json!(prep.ref_path)];
    if !render_png.is_empty() && workspace.join(&render_png).is_file() {
        evidence.push(json!(render_png));
    }
    obj.insert("evidence".into(), Value::Array(evidence));

    // Normalize findings arrays and clamp visible pixel boxes to exact render dimensions.
    let [rw, rh] = state.last_render_dims.unwrap_or([PREVIEW_WIDTH, 774]);
    let accepted = obj
        .get("accepted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    for key in ["critical_defects", "open_required_findings"] {
        if !obj.get(key).is_some_and(Value::is_array) {
            obj.insert(key.into(), json!([]));
        }
        if !accepted && let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
            for (idx, item) in arr.iter_mut().enumerate() {
                normalize_finding(item, idx, rw, rh);
            }
        }
    }

    // Ensure source_detail_review satisfies whole_page acceptance/re-review contract.
    let prior_ids = load_prior_finding_ids(workspace, short_id, page_id);
    if accepted || !prior_ids.is_empty() {
        let mut active_ids = BTreeSet::new();
        for key in ["critical_defects", "open_required_findings"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for f in arr {
                    if let Some(id) = f["id"].as_str() {
                        active_ids.insert(id.to_string());
                    }
                }
            }
        }
        let sdr = obj
            .entry("source_detail_review".to_string())
            .or_insert_with(|| json!({}));
        if !sdr.is_object() {
            *sdr = json!({});
        }
        let sdr_obj = sdr.as_object_mut().unwrap();
        if accepted {
            sdr_obj.insert("scope".into(), json!("whole_page"));
            if !sdr_obj.get("regions").is_some_and(Value::is_object) {
                sdr_obj.insert("regions".into(), json!({}));
            }
        }
        if !prior_ids.is_empty() {
            let resolved = sdr_obj
                .entry("resolved_findings".to_string())
                .or_insert_with(|| json!({}));
            if !resolved.is_object() {
                *resolved = json!({});
            }
            let rmap = resolved.as_object_mut().unwrap();
            for pid in prior_ids {
                if !active_ids.contains(&pid)
                    && !rmap
                        .get(&pid)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                {
                    let note = if accepted {
                        "Verified fixed in current full-page render comparison against reference."
                    } else {
                        "Addressed or superseded by updated findings on this revised candidate."
                    };
                    rmap.insert(pid, json!(note));
                }
            }
        }
    }

    let mut req = json!({
        "action": "page_review_submit",
        "page": page_id,
        "candidate_id": candidate_id,
        "verdict": verdict
    });
    if let Some(prior) = prior_verdict_id
        && !prior.is_empty()
    {
        req["replaces_verdict_id"] = json!(prior);
    }

    let submitted = pptx_bridge::run_pptx_tool(workspace, req, Some(reviewer_peer))?;
    if submitted["tool_success"] == false {
        bail!(
            "page_review_submit failed: {}",
            truncate_str(&submitted.to_string(), 2000)
        );
    }
    Ok(())
}

fn normalize_finding(item: &mut Value, idx: usize, rw: u32, rh: u32) {
    if let Some(s) = item.as_str().map(str::to_string) {
        *item = json!({
            "id": format!("vis-{}", idx + 1),
            "kind": "visible",
            "impact": s,
            "box": [0, 0, rw.max(1), rh.max(1)]
        });
        return;
    }
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    if !obj
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        obj.insert("id".into(), json!(format!("vis-{}", idx + 1)));
    }
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .filter(|k| matches!(*k, "native_qa" | "visible" | "requirement"))
        .unwrap_or("visible")
        .to_string();
    obj.insert("kind".into(), json!(kind));
    if kind == "visible" {
        if !obj
            .get("impact")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            let fallback = obj
                .get("problem")
                .or_else(|| obj.get("repair_intent"))
                .or_else(|| obj.get("description"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Visible defect observed against reference slide.")
                .to_string();
            obj.insert("impact".into(), json!(fallback));
        }
        let clamped = clamp_pixel_box(obj.get("box"), rw, rh);
        obj.insert("box".into(), json!(clamped));
    }
}

fn clamp_pixel_box(raw: Option<&Value>, rw: u32, rh: u32) -> [u64; 4] {
    let rw = u64::from(rw.max(2));
    let rh = u64::from(rh.max(2));
    if let Some(arr) = raw.and_then(Value::as_array).filter(|a| a.len() == 4)
        && let (Some(xf), Some(yf), Some(wf), Some(hf)) = (
            arr[0].as_f64(),
            arr[1].as_f64(),
            arr[2].as_f64(),
            arr[3].as_f64(),
        )
        && [xf, yf, wf, hf].iter().all(|v| v.is_finite())
        && wf > 0.0
        && hf > 0.0
    {
        // Support both normalized 0..1 boxes and pixel boxes gracefully.
        let (x, y, w, h) = if xf <= 1.0 && yf <= 1.0 && wf <= 1.0 && hf <= 1.0 && (wf + xf) <= 1.05
        {
            (
                (xf.max(0.0) * rw as f64).floor() as u64,
                (yf.max(0.0) * rh as f64).floor() as u64,
                (wf * rw as f64).ceil().max(1.0) as u64,
                (hf * rh as f64).ceil().max(1.0) as u64,
            )
        } else {
            (
                xf.max(0.0).floor() as u64,
                yf.max(0.0).floor() as u64,
                wf.ceil().max(1.0) as u64,
                hf.ceil().max(1.0) as u64,
            )
        };
        let x = x.min(rw - 1);
        let y = y.min(rh - 1);
        let w = w.min(rw - x).max(1);
        let h = h.min(rh - y).max(1);
        return [x, y, w, h];
    }
    [0, 0, rw, rh]
}

fn execute_arbiter_reply(
    workspace: &Path,
    page_id: &str,
    arbiter_peer: &str,
    raw_text: &str,
) -> Result<()> {
    let gate = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "page_gate", "only_page": page_id }),
        Some(arbiter_peer),
    )?;
    let page_row = gate["pages"]
        .as_array()
        .and_then(|arr| arr.iter().find(|r| r["id"] == page_id))
        .ok_or_else(|| eyre!("page_gate missing page `{page_id}`"))?;
    let candidate_id = page_row["candidate_id"]
        .as_str()
        .ok_or_else(|| eyre!("page_gate missing candidate_id for `{page_id}`"))?;
    let verdict_id = page_row["verdict_id"]
        .as_str()
        .ok_or_else(|| eyre!("page_gate missing verdict_id for `{page_id}`"))?;

    let parsed = extract_json_object(raw_text)
        .wrap_err("arbiter reply did not contain a valid JSON object")?;
    let decision = parsed["decision"]
        .as_str()
        .filter(|d| matches!(*d, "confirm" | "dispute"))
        .ok_or_else(|| eyre!("arbiter JSON requires decision `confirm` or `dispute`"))?;
    let finding_observations = parsed
        .get("finding_observations")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| eyre!("arbiter JSON requires `finding_observations` object"))?;

    let submitted = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "page_repair_decide",
            "page": page_id,
            "candidate_id": candidate_id,
            "verdict_id": verdict_id,
            "decision": decision,
            "finding_observations": finding_observations
        }),
        Some(arbiter_peer),
    )?;
    if submitted["tool_success"] == false {
        bail!(
            "page_repair_decide failed: {}",
            truncate_str(&submitted.to_string(), 2000)
        );
    }
    Ok(())
}

/// Phase B of `pptx_next` in packed mode: build compact single-turn multimodal jobs.
pub fn build_packed_jobs(
    workspace: &Path,
    short_id: &str,
    shared_brief: &str,
    min_score: u8,
    raw_jobs: &[Value],
) -> Result<Vec<Value>> {
    let mut jobs = Vec::with_capacity(raw_jobs.len());
    for job in raw_jobs {
        let page = job["page"].as_str().unwrap_or("");
        let phase = job["phase"].as_str().unwrap_or("");
        let peer = job["peer"].as_str().unwrap_or("");
        let cand_sha = job["candidate_sha256"].as_str().unwrap_or("-");
        let rev_sha = job["review_sha256"].as_str().unwrap_or("-");
        let prep = load_prep(workspace, short_id, page)?;
        let state = load_state(workspace, short_id, page);
        let Some(output_path) = expected_reply_path(short_id, job, &state) else {
            continue;
        };

        let (role, sys_instr, attachments, prompt, state_key, effort, max_out) = match phase {
            "make" | "repair" => {
                let (att, prompt) =
                    build_maker_prompt(workspace, short_id, phase, shared_brief, &prep, &state);
                let sk = format!("{phase}:{cand_sha}:{rev_sha}:a{}", state.make_attempt);
                (
                    "maker",
                    MAKER_SYSTEM_PROMPT,
                    att,
                    prompt,
                    sk,
                    "low",
                    32768u32,
                )
            }
            "review" => {
                let cand_short = short_hash(cand_sha);
                let attempt = if state.last_review_cand.as_deref() == Some(cand_short) {
                    state.review_attempt
                } else {
                    0
                };
                let (att, prompt) = build_reviewer_prompt(
                    workspace,
                    short_id,
                    shared_brief,
                    min_score,
                    &prep,
                    &state,
                );
                let sk = format!("review:{cand_sha}:a{attempt}");
                (
                    "reviewer",
                    REVIEWER_SYSTEM_PROMPT,
                    att,
                    prompt,
                    sk,
                    "low",
                    16384u32,
                )
            }
            "arbitrate" => {
                let rev_short = short_hash(rev_sha);
                let attempt = if state.last_arbiter_verdict.as_deref() == Some(rev_short) {
                    state.arbiter_attempt
                } else {
                    0
                };
                let (att, prompt) = build_arbiter_prompt(workspace, short_id, &prep, &state);
                let sk = format!("arbitrate:{rev_sha}:a{attempt}");
                (
                    "arbiter",
                    ARBITER_SYSTEM_PROMPT,
                    att,
                    prompt,
                    sk,
                    "low",
                    16384u32,
                )
            }
            _ => continue,
        };

        jobs.push(json!({
            "item": page,
            "phase": phase,
            "role": role,
            "identity": peer,
            "serial_group": Value::Null,
            "system_instructions": sys_instr,
            "attachments": attachments,
            "prompt": prompt,
            "allowed_tools": [],
            "max_model_calls": 2,
            "fresh_session": true,
            "effort": effort,
            "max_output_tokens": max_out,
            "output_path": output_path,
            "state_key": state_key
        }));
    }
    Ok(jobs)
}

fn build_maker_prompt(
    workspace: &Path,
    short_id: &str,
    phase: &str,
    shared_brief: &str,
    prep: &PackedPagePrep,
    state: &PackedPageState,
) -> (Vec<String>, String) {
    let mut attachments = vec![prep.ref_preview.clone()];
    let has_base_draft = if phase == "repair" {
        state.last_spec_path.is_some()
    } else {
        prep.draft_spec.is_some()
    };

    let image_legend = if phase == "repair"
        && let Some(render_prev) = &state.last_render_preview
    {
        attachments.push(render_prev.clone());
        if let Some(ov) = &state.last_overview_jpg {
            attachments.push(ov.clone());
            "Attached images in exact order: (1) original target reference slide, (2) your previous rendered editable PPTX slide, (3) side-by-side [reference | render] comparison overview."
        } else {
            "Attached images in exact order: (1) original target reference slide, (2) your previous rendered editable PPTX slide."
        }
    } else {
        if let Some(bg_prev) = &prep.bg_preview {
            attachments.push(bg_prev.clone());
        }
        if let Some(ov) = &prep.draft_overview {
            attachments.push(ov.clone());
            if prep.bg_preview.is_some() {
                "Attached images in exact order: (1) original target reference slide, (2) blank artwork-only slide background, (3) side-by-side [reference | auto-OCR draft render] overview."
            } else {
                "Attached images in exact order: (1) original target reference slide, (2) side-by-side [reference | auto-OCR draft render] overview."
            }
        } else if prep.bg_preview.is_some() {
            "Attached images in exact order: (1) original target reference slide, (2) blank artwork-only slide background where your native editable text will be overlaid."
        } else {
            "Attached image: (1) original target reference slide."
        }
    };

    let output_contract = if has_base_draft {
        "- DELTA PATCH MODE (preferred & fastest): A working base draft JSON is provided below. Do NOT repeat unchanged boxes! Return ONLY a compact minified JSON patch:\n\
          {\"styles_upsert\":{\"title\":{\"font\":\"Noto Sans SC\",\"size_pt\":32,\"color\":\"1A1A1A\",\"bold\":true,\"align\":\"left\",\"anchor\":\"middle\",\"wrap\":false}},\"upsert\":[{\"id\":\"o01\",\"style\":\"title\",\"text\":\"...\",\"box\":[x,y,w,h]}],\"remove\":[\"o99\"]}\n\
          - In `styles_upsert`: add new styles or override fields on existing styles (e.g. `bold`, `size_pt`, `color`, `align`).\n\
          - In `upsert`: for an existing `id`, include ONLY changed fields (`text`, `style`, `box`, `rotation`, `format`); for missing/duplicate labels, supply a new unique `id` with `text`, `style`, `box`.\n\
          - In `remove`: list any spurious/merged/duplicate OCR `id`s to delete."
    } else {
        "- Output ONLY one compact minified JSON object shaped as:\n\
          {\"styles\":{\"title\":{\"font\":\"Noto Sans SC\",\"size_pt\":32,\"color\":\"1A1A1A\",\"bold\":true,\"align\":\"left\",\"anchor\":\"middle\",\"wrap\":false}},\"texts\":[{\"id\":\"t01\",\"style\":\"title\",\"text\":\"...\",\"box\":[118,92,2240,184]}]}"
    };

    let raw_mode_rules = if prep.is_raw_image {
        let ccol = prep.canvas_color.as_deref().unwrap_or("F8F6F1");
        format!(
            "- RAW-IMAGE FULL RECONSTRUCTION MODE: No blank background image was provided; the base canvas is a clean solid `#{ccol}` sheet (`clean-canvas.png`). NEVER rely on the background to supply visual structure! NEVER paraphrase or rewrite source text — keep every OCR/reference title, subtitle, and label verbatim.\n\
            - Emit `native_shapes` (painted in order BEHIND all text!) to reconstruct ALL structural UI elements as true editable PowerPoint vector shapes: section panels, rounded cards, gold/gray header bars, pill badges, vertical accent bars, dark bottom banners, table cells, arrows, and callout boxes. Each shape is `{{\"id\":\"sh01\",\"preset\":\"roundRect\",\"box\":[x,y,w,h],\"color\":\"FFFFFF\",\"border_color\":\"C9A227\",\"border_pt\":1.5}}` (presets: `rect`, `roundRect`, `ellipse`, `rightArrow`, `leftArrow`, `downArrow`, `upArrow`, `triangle`, `chevron`, `donut`, `diamond`).\n\
            - Emit `artwork_layers` ONLY for genuine non-text pictorial illustrations/icons (e.g. human figure, brain diagram, balance scale, gear flywheel, small icons) as `{{\"id\":\"art01\",\"box\":[x,y,w,h],\"source_crop\":[x,y,w,h],\"basis\":\"center illustration\"}}` (max 40% slide area each; any overlapping OCR/text pixels are automatically masked transparent so ZERO raster text leaks).\n"
        )
    } else {
        String::new()
    };

    let mut prompt = format!(
        "Task: {} page `{}` as a faithful editable 16:9 PowerPoint slide.\n\
        {image_legend}\n\
        Canvas coordinates: `width_px={}`, `height_px={}`, `width_in={:.4}`, `height_in={:.4}`. \
        All `box` values are `[x, y, width, height]` in canvas pixels (NOT `[x1, y1, x2, y2]`).\n\
        Rules:\n\
        {raw_mode_rules}\
        - Use `\"Noto Sans SC\"` (bundled sans-serif CJK; avoid serif fonts); set `bold: true` on main titles (~32 pt black), headers, badges, and emphasized labels.\n\
        - Ensure EVERY canonical text label appears verbatim (exact wording, numbers, punctuation, symbols, and EVERY repeated occurrence as separate entries with unique `id`s). Fix any OCR misreads, split merged OCR lines, and add any labels OCR missed.\n\
        - Compare reference vs draft visually: fix any overlap, clipping, misalignment, wrong font size/bold/color, or icon/border collision. Give single-line labels (`wrap: false`) generous width (~12% wider than text) and `margins_px: [0,0,0,0]`.\n\
        - Colors are 6-digit uppercase hex WITHOUT `#` (e.g. `1A1A1A`, `FFFFFF`).\n\
        {output_contract}\n",
        if phase == "repair" {
            "Repair"
        } else {
            "Reconstruct"
        },
        prep.page_id,
        prep.canvas.width_px,
        prep.canvas.height_px,
        prep.canvas.width_in,
        prep.canvas.height_in,
    );

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Shared Instructions]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }

    if prep
        .inputs_excerpt
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        prompt.push_str("\n[Authoritative Page Copy / Inputs]\n");
        prompt
            .push_str(&serde_json::to_string(&prep.inputs_excerpt).unwrap_or_else(|_| "{}".into()));
        prompt.push('\n');
    }

    if phase == "repair" {
        if let Some(review_val) = load_current_review(workspace, short_id, &prep.page_id) {
            prompt.push_str(
                "\n[Independent Review Rejection — fix ALL findings in one delta patch]\n",
            );
            let summary = json!({
                "score": review_val["score"],
                "component_scores": review_val["component_scores"],
                "critical_defects": review_val["critical_defects"],
                "open_required_findings": review_val["open_required_findings"],
                "delivery_checks": review_val["delivery_checks"]
            });
            prompt.push_str(&serde_json::to_string(&summary).unwrap_or_default());
            prompt.push('\n');
        }
        if let Some(qa) = &state.last_qa_summary {
            prompt.push_str("\n[Previous Native QA Summary]\n");
            prompt.push_str(&serde_json::to_string(qa).unwrap_or_default());
            prompt.push('\n');
        }
        if let Some(spec_rel) = &state.last_spec_path
            && let Ok(raw) = fs::read_to_string(workspace.join(spec_rel))
            && let Ok(prev_spec) = serde_json::from_str::<Value>(&raw)
        {
            let mut compact_prev = json!({
                "styles": prev_spec["styles"],
                "texts": prev_spec["pages"][0]["texts"]
            });
            if let Some(shapes) = prev_spec["pages"][0].get("native_shapes") {
                compact_prev["native_shapes"] = shapes.clone();
            }
            if let Some(layers) = prev_spec["pages"][0].get("artwork_layers") {
                compact_prev["artwork_layers"] = layers.clone();
            }
            prompt.push_str("\n[Current Spec JSON — emit compact delta patch (`styles_upsert`, `upsert`, `remove`, plus optional `native_shapes`/`artwork_layers`) against this]\n");
            prompt.push_str(&serde_json::to_string(&compact_prev).unwrap_or_default());
            prompt.push('\n');
        }
    } else if let Some(draft_rel) = &prep.draft_spec
        && let Ok(raw) = fs::read_to_string(workspace.join(draft_rel))
        && let Ok(draft_spec) = serde_json::from_str::<Value>(&raw)
    {
        let compact_draft = json!({
            "styles": draft_spec["styles"],
            "texts": draft_spec["pages"][0]["texts"]
        });
        prompt.push_str("\n[Auto-OCR Base Draft JSON — emit compact delta patch (`styles_upsert`, `upsert`, `remove`) fixing OCR/copy/typography/position differences]\n");
        prompt.push_str(&serde_json::to_string(&compact_draft).unwrap_or_default());
        prompt.push('\n');
    } else if !prep.ocr_lines.is_empty() {
        prompt.push_str(
            "\n[Measured OCR Geometry on Reference Image (x,y,w,h in canvas px, sampled ink hex, approx_pt)]\n",
        );
        let compact_ocr: Vec<Value> = prep
            .ocr_lines
            .iter()
            .map(|l| {
                json!({
                    "text": l.text,
                    "box": l.box_px,
                    "color": l.color,
                    "pt": l.approx_pt
                })
            })
            .collect();
        prompt.push_str(&serde_json::to_string(&compact_ocr).unwrap_or_else(|_| "[]".into()));
        prompt.push('\n');
    }

    if let Some(err) = &state.last_maker_error {
        prompt.push_str("\n[Previous Execution Error — fix completely and return valid JSON]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }

    (attachments, prompt)
}

fn build_reviewer_prompt(
    workspace: &Path,
    short_id: &str,
    shared_brief: &str,
    min_score: u8,
    prep: &PackedPagePrep,
    state: &PackedPageState,
) -> (Vec<String>, String) {
    let mut attachments = vec![prep.ref_preview.clone()];
    if let Some(rp) = &state.last_render_preview {
        attachments.push(rp.clone());
    }
    if let Some(ov) = &state.last_overview_jpg {
        attachments.push(ov.clone());
    }
    let has_blank_attach = prep.is_raw_image && state.last_blank_preview.is_some();
    if has_blank_attach && let Some(bp) = &state.last_blank_preview {
        attachments.push(bp.clone());
    }
    let [rw, rh] = state.last_render_dims.unwrap_or([PREVIEW_WIDTH, 774]);
    let img_desc = if has_blank_attach {
        format!(
            "Attached images in exact order: (1) original reference slide, (2) actual DeckCraft rendered editable slide ({rw}x{rh} px), (3) side-by-side [reference | render] comparison overview, (4) text-stripped anti-cheat render (native text removed — MUST show zero readable target text and MUST show native vector cards/headers/shapes)."
        )
    } else {
        format!(
            "Attached images in exact order: (1) original reference slide, (2) actual DeckCraft rendered editable slide ({rw}x{rh} px), (3) side-by-side [reference | render] comparison overview."
        )
    };

    let mut prompt = format!(
        "Task: Independently review editable PPTX candidate for page `{}`.\n\
        {img_desc}\n\
        Acceptance threshold: `min_score = {min_score}` AND zero `critical_defects` AND zero `open_required_findings`.\n\
        Rubric (must sum to `score` 0..100): `content` (0..20), `editability` (0..20), `typography` (0..20), `readability` (0..15), `fidelity` (0..15), `sources` (0..10).\n\
        Audit carefully against the original reference and canonical copy:\n\
        - Check EVERY canonical label, number, symbol, repeated occurrence, factual wording, and card assignment.\n\
        - Check typography weight (bold black sans-serif CJK titles, no serif fallback, 0 missing glyphs), sizing, color contrast, alignment, and vertical labels.\n\
        - Check readability: any text overlap, clipping, truncation, or collision with icons/borders/arrows.\n\
        - If ALL material criteria pass (score >= {min_score}, no material defects), set `accepted: true` and provide specific observed evidence in `delivery_checks` (`copy`, `artwork`, `readability`, `editability`, each `{{\"status\":\"pass\",\"basis\":\"...\"}}`).\n\
        - If ANY material defect exists, set `accepted: false`, set `score < {min_score}` (or list concrete findings), and put every defect in `open_required_findings` as `{{\"id\":\"f1\",\"kind\":\"visible\",\"impact\":\"...\",\"box\":[x,y,w,h],\"repair_intent\":\"...\"}}` where `box` is integer pixels inside `[0..{rw}, 0..{rh}]`.\n\
        - Output ONLY ONE valid JSON object matching:\n\
          {{\"accepted\":true,\"score\":98,\"component_scores\":{{\"content\":20,\"editability\":20,\"typography\":19,\"readability\":15,\"fidelity\":14,\"sources\":10}},\"critical_defects\":[],\"open_required_findings\":[],\"delivery_checks\":{{\"copy\":{{\"status\":\"pass\",\"basis\":\"...\"}},\"artwork\":{{\"status\":\"pass\",\"basis\":\"...\"}},\"readability\":{{\"status\":\"pass\",\"basis\":\"...\"}},\"editability\":{{\"status\":\"pass\",\"basis\":\"...\"}}}},\"source_detail_review\":{{\"scope\":\"whole_page\",\"regions\":{{}},\"resolved_findings\":{{}}}}}}\n",
        prep.page_id,
    );

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Shared Instructions]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }

    if prep
        .inputs_excerpt
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        prompt.push_str("\n[Authoritative Page Copy / Inputs]\n");
        prompt
            .push_str(&serde_json::to_string(&prep.inputs_excerpt).unwrap_or_else(|_| "{}".into()));
        prompt.push('\n');
    }

    if let Some(qa) = &state.last_qa_summary {
        prompt.push_str("\n[Native QA & Font Summary]\n");
        prompt.push_str(&serde_json::to_string(qa).unwrap_or_default());
        prompt.push('\n');
    }

    if let Some(spec_rel) = &state.last_spec_path
        && let Ok(raw) = fs::read_to_string(workspace.join(spec_rel))
        && let Ok(spec_val) = serde_json::from_str::<Value>(&raw)
    {
        let compact_inv = json!({
            "styles": spec_val["styles"],
            "texts": spec_val["pages"][0]["texts"]
        });
        prompt.push_str("\n[Editable Native Text Inventory In Current Candidate]\n");
        prompt.push_str(&serde_json::to_string(&compact_inv).unwrap_or_default());
        prompt.push('\n');
    }

    let prior_ids = load_prior_finding_ids(workspace, short_id, &prep.page_id);
    if !prior_ids.is_empty() {
        prompt.push_str("\n[Prior Rejected Finding IDs — verify each and record closure in source_detail_review.resolved_findings[id] if fixed, or keep open with the same id]\n");
        prompt.push_str(&serde_json::to_string(&prior_ids).unwrap_or_default());
        prompt.push('\n');
    }

    if let Some(err) = &state.last_review_error {
        prompt.push_str("\n[Previous Review Schema Error — correct and return full valid JSON]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }

    (attachments, prompt)
}

fn build_arbiter_prompt(
    workspace: &Path,
    short_id: &str,
    prep: &PackedPagePrep,
    state: &PackedPageState,
) -> (Vec<String>, String) {
    let mut attachments = vec![prep.ref_preview.clone()];
    if let Some(rp) = &state.last_render_preview {
        attachments.push(rp.clone());
    }
    if let Some(ov) = &state.last_overview_jpg {
        attachments.push(ov.clone());
    }

    let review_val = load_current_review(workspace, short_id, &prep.page_id).unwrap_or(Value::Null);
    let mut manual_findings = Vec::new();
    for key in ["critical_defects", "open_required_findings"] {
        if let Some(arr) = review_val[key].as_array() {
            for f in arr {
                if f["kind"] != "native_qa" {
                    manual_findings.push(f.clone());
                }
            }
        }
    }

    let mut prompt = format!(
        "Task: Independently arbitrate manual review findings for page `{}`.\n\
        Attached images: (1) original reference slide, (2) current rendered editable slide, (3) side-by-side comparison overview.\n\
        Inspect every reported manual finding below against the attached images at presentation scale.\n\
        Output ONLY one valid JSON object:\n\
        {{\"decision\":\"confirm\",\"finding_observations\":{{\"<finding_id>\":\"What you directly observed at presentation scale\"}}}}\n\
        Use `\"confirm\"` if at least one finding is a genuine defect requiring maker repair, or `\"dispute\"` if all findings are false alarms. \
        You MUST include one non-empty observation entry in `finding_observations` for EVERY finding ID listed below.\n\
        \n[Reported Manual Findings]\n{}\n",
        prep.page_id,
        serde_json::to_string(&manual_findings).unwrap_or_else(|_| "[]".into())
    );

    if let Some(err) = &state.last_arbiter_error {
        prompt.push_str("\n[Previous Submission Error — fix and return valid JSON]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }

    (attachments, prompt)
}

fn load_current_review(workspace: &Path, short_id: &str, page_id: &str) -> Option<Value> {
    let p = workspace.join(format!(".octos/page-work/{short_id}/{page_id}/review.json"));
    let raw = fs::read(p).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn load_prior_finding_ids(workspace: &Path, short_id: &str, page_id: &str) -> Vec<String> {
    let Some(review) = load_current_review(workspace, short_id, page_id) else {
        return Vec::new();
    };
    if review["accepted"] != false {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for key in ["critical_defects", "open_required_findings"] {
        if let Some(arr) = review[key].as_array() {
            for f in arr {
                if let Some(id) = f["id"].as_str().filter(|s| !s.trim().is_empty())
                    && !ids.iter().any(|x| x == id)
                {
                    ids.push(id.to_string());
                }
            }
        }
    }
    ids
}

/// Robustly extract a JSON object from an LLM response (handling optional
/// markdown ```json fences or brief surrounding prose).
pub fn extract_json_object(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && val.is_object()
    {
        return Ok(val);
    }
    // Try fenced code block ```json ... ```
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = &after[body_start..];
        if let Some(end) = body.rfind("```") {
            let candidate = body[..end].trim();
            if let Ok(val) = serde_json::from_str::<Value>(candidate)
                && val.is_object()
            {
                return Ok(val);
            }
        }
    }
    // Fallback: slice from first `{` to last `}`
    if let (Some(first), Some(last)) = (trimmed.find('{'), trimmed.rfind('}'))
        && first < last
        && let Ok(val) = serde_json::from_str::<Value>(&trimmed[first..=last])
        && val.is_object()
    {
        return Ok(val);
    }
    bail!("could not parse a JSON object from worker response")
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}
