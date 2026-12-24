//! Codex-style single-owner DeckCraft + VectorCraft restyle workflow (`workflow = "pptx_restyle"`).
//!
//! Opens an existing `.pptx`, extracts its exact source text shapes & speaker notes
//! via pure-Rust DeckCraft (`extract_manuscript`), lets one page author restyle each
//! slide in parallel (with a bold 2× point-coordinate ruler, native DrawingML shapes,
//! and optional `vectorcraft-trace` vectorization), and assembles the final `.pptx`
//! preserving 100% of source paragraphs/runs and speaker notes with zero PowerPoint
//! or LibreOffice dependency.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use eyre::{Context as _, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{pptx_bridge, pptx_direct};

pub const MODE_CODE: &str = "code";
pub const MODE_JSON: &str = "json";

const PREVIEW_WIDTH: u32 = 1376;
const MAX_BUILD_ROUNDS: u32 = 4;
const MAX_ATTEMPTS: u32 = 10;
const MAX_ERROR_CHARS: usize = 2000;
const MAX_NEXT_JOBS_BYTES: usize = 180_000;
const RUST_EXEC_TIMEOUT: Duration = Duration::from_secs(15);

const RESTYLE_CODE_SYSTEM_PROMPT: &str = "\
You are an editorial presentation designer & Rust engineer restyling an existing PowerPoint deck directly on the pure-Rust DeckCraft engine (zero Python).\n\
Output ONLY one complete, self-contained Edition 2024 Rust program (`include!(\"restyle_sdk.rs\"); fn main() { ... }`) — no prose outside the code block.\n\
Code craft rule: use `for` loops, slices, and small helper functions for tables, rows, charts, and dot matrices so your program stays compact (~4–10 KB) and maintainable. Compute coordinates cleanly in `pt` (`960×540` canvas).\n\
Visual craft rule: favor borderless warm-paper editorial restraint, generous whitespace, and thin hairlines (`0.6–0.8pt` `RULE`, `1.1pt SLATE` for booktabs table top rules) over heavy dark fills or bordered cards. When a blank `background` plate is supplied, NEVER paint an opaque shape over any pre-drawn icon listed in `[Blank-Plate Icon Clusters]` — keep container frames transparent (`fill(\"none\").border(RULE, 0.7)`) so every blank-plate illustration stays 100% uncovered.\n\
Alignment & precision rule: ALWAYS set `.anchor(\"middle\")` on single-line labels, compute dot/swatch centers at exact `cy = y + h / 2.0`, use `ring(...)` (true circular outline) rather than rounded rectangles for hollow rating dots, NEVER draw duplicate circles over verbatim `①②③•` markers, explicitly set `.rot(0.0)` when turning a rotated source label horizontal, and keep every element inside safe canvas margins (`x=24..sw-24, y=12..sh-6`).\n\
Typography rule: `restyle_sdk.rs` defaults to `Noto Sans SC` + `Inter`. Preserve EVERY `shape_index` from `[Source Manuscript Text Shapes]` verbatim (speaker notes are preserved automatically). Ensure `wrap(true)` on multiline descriptions and give narrow columns enough width so text never overflows or wraps to 1–2 char orphans.\n\
End `main()` with `emit_slide_spec(slide_index, background_or_hex, &shapes, &texts);` (or `build_and_audit(slide_index, background_or_hex, &shapes, &texts);`).";

const RESTYLE_CODE_SDK_SUMMARY: &str = "\
SDK (`include!(\"restyle_sdk.rs\");`, zero dependencies, Edition 2024):\n\
- Palette constants: `INK` (#352F2D), `SLATE` (#425D64), `CLAY` (#86534A), `MUTED` (#615952), `RULE` (#ACA198), `ROSE` (#C9A79E), `MIST` (#AAB5B7), `PINK` (#EFDFDA), `ICE` (#DBE3E5), `PAPER` (#F5F2EE), `WHITE` (#FFFFFF) — or any `\"#RRGGBB\"` hex string.\n\
- Text builder: `txt(shape_index, x, y, w, h).size(pt).color(hex).bold(bool).italic(bool).align(\"left|center|right\").anchor(\"top|middle|bottom\").wrap(bool).line_spacing(f).rot(deg).para_sizes(&[...]).para_colors(&[...]).para_bolds(&[...]).emphasis(hex)`\n\
- Shape builders (id accepts `&str` or integer): `rect(id, x, y, w, h).fill(hex_or_none).border(hex, pt).radius(pt).dash(\"dash|dot\").z(i32).rot(deg)`, `dot(id, cx, cy, r, fill)`, `ring(id, cx, cy, r, border, pt)`, `seg(id, x0, y0, x1, y1, color, pt)`, `hline(id, x0, x1, y, color, pt)`, `vline(id, x, y0, y1, color, pt)`, `arrow(id, x0, y0, x1, y1, color, pt)`, `arc(id, cx, cy, rx, ry, deg0, deg1, color, pt)` (plus `.path(\"M ... L ...\")`, `.head_end(\"triangle\")`, `.tail_end(\"triangle\")`, `.no_arrow()`).\n\
- Emit: `emit_slide_spec(slide_index, bg_path_or_hex_color, &shapes, &texts);`";

const RESTYLE_PLAN_SYSTEM_PROMPT: &str = "\
You are a visual layout planner preparing a structured coordinate blueprint for a pure-text presentation code author.\n\
Inspect the reference/source slide with its pt coordinate ruler and (when attached) the clean blank line-art background plate.\n\
Output ONLY one compact JSON object with no markdown fences:\n\
{\"cluster_labels\":[\"<3-6 word semantic label matching each blank_clusters box in exact order>\"],\"layout_notes\":\"<concise 960x540 pt layout blueprint covering masthead, column/band coordinates, booktabs/hairline rules, chart types with exact data proportions from the source manuscript, and safe clearance zones around every blank-plate icon cluster>\"}\n\
Keep cluster labels strictly aligned 1:1 with `[Blank-Plate Icon Clusters]` (empty array when there are none) so the author never misidentifies an icon box as a chart slot. Always preserve factual numbers, dot counts, and arrow directions from `[Source Manuscript Text Shapes]`, even if a conceptual design image paraphrased them.";

const RESTYLE_BLIND_JUDGE_SYSTEM_PROMPT: &str = "\
You are an independent BLIND visual auditor verifying a restyled editable PowerPoint slide built on pure-Rust DeckCraft.\n\
You are given ONLY the ORIGINAL source slide, the clean blank background plate (if used), the rendered restyled PPTX slide (with pt ruler), the text-stripped anti-cheat render, and the verbatim source manuscript texts — with NO external reference design.\n\
Score strictly on a 100-point editorial rubric:\n\
1. Data & Fact Fidelity vs Original Source (25 pts): every number, dot count, bar length/proportion, curve, arrow direction, and label matches the original source slide & manuscript verbatim (never inverted bars, wrong dot counts, or misrouted arrows).\n\
2. Layout & Visual Hierarchy (25 pts): clean borderless editorial zones, logical reading flow, generous whitespace, hairline rules rather than heavy boxed card clutter.\n\
3. Typography & Alignment (20 pts): crisp `Inter` + `Noto Sans SC`, single-line labels vertically centered, dots/swatches centered on text midlines, zero clipped, overflowing, or 1-char orphan-wrapped text.\n\
4. Artwork Separation & Anti-Cheat Cleanliness (15 pts): zero text or opaque shapes covering pre-drawn blank-plate illustrations, clean edges, zero ghost text in the anti-cheat render.\n\
5. Borderless Editorial Polish (15 pts): cohesive warm-paper palette, crisp chart/table craft (booktabs horizontal rules, true circular dots/rings), zero visual defects.\n\
Output ONLY one compact JSON object with no markdown fences:\n\
{\"pass\":true,\"score\":95,\"defects\":[],\"harness_issue\":\"\"}\n\
Set `pass: true` only when score meets the threshold and zero material visual or factual discrepancies remain. When `pass: false`, provide concrete `shape_index` and `[x,y,w,h]` pt coordinate fixes so a text-only code author can repair every defect accurately in one pass.";

const RESTYLE_SYSTEM_PROMPT: &str = "\
You are an editorial presentation designer & engineer restyling an existing PowerPoint deck directly on the pure-Rust DeckCraft engine.\n\
Pacing: keep internal planning concise and round coordinates to the nearest 2pt so the complete JSON finishes well inside the token budget. Output ONLY one valid JSON object with no markdown fences.\n\
Typography rule: ALWAYS pair crisp geometric `latin_font: \"Inter\"` (for English words, acronyms, KPI numbers, symbols) with `font: \"Noto Sans SC\"` (for Chinese characters) — never render Latin/numbers in a CJK font.\n\
Visual craft rule: favor editorial restraint, generous whitespace, and hairline (`0.75pt`) dividers over heavy bordered white cards. When a replacement `background` plate is supplied, NEVER paint opaque cards or `canvas_color` over its paper grain or line-art illustrations — align transparent text and native vector data marks cleanly around the plate. When NO background plate is supplied, preserve intricate hardware/engineering line-art from the source slide via transparent `artwork` crops (`image` + `crop_pt`, default `\"vectorize\":false` with automatic edge-background transparency and text erasure — NEVER use `vectorize:true` on thin 1px engineering line-art; reserve `vectorize:true` only for bold solid-filled flat logos).\n\
Token-budget rule: NEVER emit >30 repetitive micro-shapes (dot/rating matrices, tiled cells) individually — use ONE shape with `repeat` (`{\"cols\":5,\"dx\":12,\"filled\":4,\"empty_color\":\"none\",\"empty_border_color\":\"9E978E\"}`).\n\
Every non-empty source text shape (`shape_index`) MUST be preserved verbatim. Speaker notes are preserved automatically.\n\
Completion criteria: your finished slide is verified by an independent visual judge (and pixel diff when a target reference is supplied). If a renderer, font, QA false-positive, or schema limitation in the harness itself prevents matching the design, include an optional `\"harness_issue\": \"...\"` string explaining what blocked you.";

const RESTYLE_JUDGE_SYSTEM_PROMPT: &str = "\
You are an independent visual auditor verifying a restyled editable PowerPoint slide built on pure-Rust DeckCraft.\n\
Compare the rendered restyled PPTX slide (and red pixel-diff overlay when a target reference is supplied) and the text-stripped anti-cheat render against the target/source reference.\n\
Pacing: keep internal reasoning brief and decisive — focus on material visual and data discrepancies rather than 1-2pt font kerning differences. Output ONLY one compact JSON object with no markdown fences.\n\
Completion criteria:\n\
1. Data & chart fidelity: every bar, progress ratio, diverging/comparison bar, dot strip, curve, arrow, and divider accurately reflects the actual values and proportions (e.g. a smaller dollar value must NEVER have a longer bar than a larger value!).\n\
2. Typography & layout: clean editorial hierarchy (`Inter` + `Noto Sans SC`), alignment, margins, legibility, and zero clipped or overflowing text. Do not fail an otherwise accurate slide solely because bundled Noto Sans SC Bold renders slightly lighter than an ultra-black display font — record engine/font/QA limitations in optional `harness_issue` instead.\n\
3. Clean separation: zero text-on-text overlap, zero text colliding with pre-drawn background art or icons, and no bar, connector, or card border cutting across text.\n\
4. Artwork & editability: icons/illustrations are unclipped with clean transparent edges and zero duplicate ghost text, and the text-stripped anti-cheat render shows zero residual text.\n\
Output schema:\n\
{\"pass\":true,\"score\":95,\"defects\":[],\"harness_issue\":\"\"}\n\
Set `pass: true` when score meets the threshold and no material visual discrepancy remains. Omit `harness_issue` (or leave it empty) unless a harness, font, renderer, or QA limitation itself caused a discrepancy. When `pass: false`, list concrete `[x,y,w,h]` pt defects so the author can fix every issue in one repair pass.";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RestylePageInput {
    pub slide_index: usize,
    #[serde(default)]
    pub reference: Option<String>,
    /// Optional explicit Stage-1 concept design image path (alias for `reference`).
    #[serde(default)]
    pub design: Option<String>,
    #[serde(default)]
    pub background: Option<String>,
    /// Optional per-slide layout blueprint (`960×540` pt zones, charts, clearance rules).
    /// When provided with `author_text_only: true`, the visual `Plan` pass is skipped.
    #[serde(default)]
    pub layout_notes: Option<String>,
    /// Optional semantic labels aligned 1:1 with `blank_clusters` so the author never
    /// confuses pre-drawn blank-plate icons with data chart areas.
    #[serde(default)]
    pub cluster_labels: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct RestyleRunOptions<'a> {
    pub mode: &'a str,
    pub shared_brief: &'a str,
    pub effort: &'a str,
    pub temperature: f64,
    pub min_score: u8,
    pub author_text_only: bool,
    pub blind_judge: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RestylePagePrep {
    pub page_id: String,
    pub slide_index: usize,
    pub source_pptx: String,
    pub slide_size_pt: [f64; 2],
    #[serde(default)]
    pub source_png: String,
    /// Original unstripped rendered source slide (`source-rendered/slide-NNN.png`) used by
    /// the Blind Judge to audit factual fidelity directly against the source deck.
    #[serde(default)]
    pub source_render_png: String,
    #[serde(default)]
    pub ref_path: String,
    #[serde(default)]
    pub has_external_reference: bool,
    pub ref_ruler: String,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub bg_preview: Option<String>,
    #[serde(default)]
    pub blank_clusters: Vec<[f64; 4]>,
    #[serde(default)]
    pub cluster_labels: Vec<String>,
    #[serde(default)]
    pub layout_notes: Option<String>,
    #[serde(default)]
    pub sdk_rel: Option<String>,
    pub has_notes: bool,
    pub source_texts: Vec<Value>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestyleStage {
    Plan,
    #[default]
    Build,
    Judge,
    Repair,
    Done,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RestylePageState {
    pub turn: u32,
    pub attempts: u32,
    pub done: bool,
    #[serde(default)]
    pub stage: RestyleStage,
    #[serde(default)]
    pub approved: bool,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub planned_cluster_labels: Vec<String>,
    #[serde(default)]
    pub planned_layout_notes: Option<String>,
    #[serde(default)]
    pub last_author_path: Option<String>,
    #[serde(default)]
    pub last_code_path: Option<String>,
    #[serde(default)]
    pub last_slide_spec_path: Option<String>,
    #[serde(default)]
    pub last_render_jpg: Option<String>,
    #[serde(default)]
    pub last_compare_jpg: Option<String>,
    #[serde(default)]
    pub last_diff_jpg: Option<String>,
    #[serde(default)]
    pub last_blank_jpg: Option<String>,
    #[serde(default)]
    pub last_visual_diff: Option<Value>,
    #[serde(default)]
    pub last_engine_audits: Option<Value>,
    #[serde(default)]
    pub last_qa: Option<Value>,
    #[serde(default)]
    pub last_judge: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_issues: Vec<Value>,
    #[serde(default)]
    pub consumed_outputs: Vec<String>,
}

fn root_dir_rel(short_id: &str) -> String {
    format!(".octos/restyle/{short_id}")
}

fn page_dir_rel(short_id: &str, page_id: &str) -> String {
    format!(".octos/restyle/{short_id}/{page_id}")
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

fn load_prep(workspace: &Path, short_id: &str, page_id: &str) -> Result<RestylePagePrep> {
    let p = prep_path(workspace, short_id, page_id);
    let raw = fs::read(&p).wrap_err_with(|| format!("read restyle prep {}", p.display()))?;
    serde_json::from_slice(&raw).wrap_err("parse restyle prep.json")
}

fn load_state(workspace: &Path, short_id: &str, page_id: &str) -> RestylePageState {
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
    state: &RestylePageState,
) -> Result<()> {
    let p = state_path(workspace, short_id, page_id);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&p, serde_json::to_vec_pretty(state)?)?;
    Ok(())
}

/// Extract the full DeckCraft manuscript + rendered source slides and prepare per-slide
/// point-coordinate ruler overlays, blank-plate icon clusters, and pure-Rust `restyle_sdk.rs`
/// (in `code` mode). Returns the ordered list of page IDs (`S01`, ...).
pub fn prepare_restyle(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    source_pptx: &str,
    pages_override: &[RestylePageInput],
    mode: &str,
    author_text_only: bool,
) -> Result<Vec<String>> {
    let base_rel = root_dir_rel(short_id);
    fs::create_dir_all(workspace.join(&base_rel))?;

    let sdk_rel = if mode == MODE_CODE {
        let rel = format!("{base_rel}/restyle_sdk.rs");
        let emitted = pptx_bridge::run_pptx_tool(
            workspace,
            json!({ "action": "restyle_sdk", "output": rel }),
            Some(coordinator),
        )?;
        if emitted["tool_success"] == false {
            bail!("restyle_sdk emit failed: {emitted}");
        }
        Some(rel)
    } else {
        None
    };

    let manuscript_rel = format!("{base_rel}/manuscript.json");
    let source_render_rel = format!("{base_rel}/source-rendered");
    let source_blank_rel = format!("{base_rel}/source-blank-rendered");
    let extracted = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "extract_manuscript",
            "input": source_pptx,
            "output": manuscript_rel,
            "render_dir": source_render_rel,
            "blank_render_dir": source_blank_rel,
            "width": PREVIEW_WIDTH
        }),
        Some(coordinator),
    )?;
    if extracted["tool_success"] == false {
        bail!("extract_manuscript failed: {extracted}");
    }

    let slide_count = extracted["slide_count"].as_u64().unwrap_or(0) as usize;
    if slide_count == 0 {
        bail!("source presentation `{source_pptx}` has no slides");
    }
    let sw = extracted["slide_size_pt"][0].as_f64().unwrap_or(960.0);
    let sh = extracted["slide_size_pt"][1].as_f64().unwrap_or(540.0);
    let slides_arr = extracted["slides"]
        .as_array()
        .ok_or_else(|| eyre!("extract_manuscript missing slides array"))?;

    let targets: Vec<RestylePageInput> = if pages_override.is_empty() {
        (1..=slide_count)
            .map(|i| RestylePageInput {
                slide_index: i,
                reference: None,
                design: None,
                background: None,
                layout_notes: None,
                cluster_labels: Vec::new(),
            })
            .collect()
    } else {
        pages_override.to_vec()
    };

    let mut page_ids = Vec::with_capacity(targets.len());
    for t in &targets {
        if t.slide_index < 1 || t.slide_index > slide_count {
            bail!(
                "slide_index {} out of range 1..={slide_count}",
                t.slide_index
            );
        }
        let pid = format!("S{:02}", t.slide_index);
        let dir_rel = page_dir_rel(short_id, &pid);
        fs::create_dir_all(workspace.join(&dir_rel))?;

        let source_png_rel = format!("{source_render_rel}/slide-{:03}.png", t.slide_index);
        let source_art_png_rel = format!("{source_blank_rel}/slide-{:03}.png", t.slide_index);
        let external_ref = t.design.clone().or_else(|| t.reference.clone());
        let has_external_reference = external_ref.is_some();
        let ref_img_rel = external_ref.unwrap_or_else(|| source_png_rel.clone());
        let ref_img = image::open(workspace.join(&ref_img_rel))
            .wrap_err_with(|| format!("open restyle reference `{ref_img_rel}`"))?;
        let ref_ruler_rel = format!("{dir_rel}/ref-ruler.jpg");
        pptx_direct::save_ruler_overlay_jpeg(
            &ref_img.to_rgb8(),
            &workspace.join(&ref_ruler_rel),
            PREVIEW_WIDTH,
            sw.round().max(1.0) as u32,
            sh.round().max(1.0) as u32,
        )?;

        let (bg_preview, blank_clusters) = if let Some(bg) = &t.background {
            let bg_img = image::open(workspace.join(bg))
                .wrap_err_with(|| format!("open restyle background `{bg}`"))?;
            let prev_rel = format!("{dir_rel}/bg-1376.jpg");
            pptx_direct::save_jpeg_preview(&bg_img, &workspace.join(&prev_rel), PREVIEW_WIDTH)?;
            let clusters = pptx_bridge::run_pptx_tool(
                workspace,
                json!({
                    "action": "blank_clusters",
                    "image": bg,
                    "slide_size_pt": [sw, sh]
                }),
                Some(coordinator),
            )
            .ok()
            .and_then(|v| {
                v["clusters"].as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            let a = c.as_array().filter(|a| a.len() == 4)?;
                            Some([
                                a[0].as_f64()?,
                                a[1].as_f64()?,
                                a[2].as_f64()?,
                                a[3].as_f64()?,
                            ])
                        })
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default();
            (Some(prev_rel), clusters)
        } else {
            (None, Vec::new())
        };

        let sinfo = &slides_arr[t.slide_index - 1];
        let source_texts = sinfo["texts"].as_array().cloned().unwrap_or_default();
        let has_notes = sinfo["has_notes"].as_bool().unwrap_or(false);
        let layout_notes = t
            .layout_notes
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let needs_plan = author_text_only && layout_notes.is_none();

        let prep = RestylePagePrep {
            page_id: pid.clone(),
            slide_index: t.slide_index,
            source_pptx: source_pptx.to_string(),
            slide_size_pt: [sw, sh],
            source_png: source_art_png_rel,
            source_render_png: source_png_rel,
            ref_path: ref_img_rel,
            has_external_reference,
            ref_ruler: ref_ruler_rel,
            background: t.background.clone(),
            bg_preview,
            blank_clusters,
            cluster_labels: t.cluster_labels.clone(),
            layout_notes,
            sdk_rel: sdk_rel.clone(),
            has_notes,
            source_texts,
        };
        fs::write(
            prep_path(workspace, short_id, &pid),
            serde_json::to_vec_pretty(&prep)?,
        )?;
        let initial_state = RestylePageState {
            stage: if needs_plan {
                RestyleStage::Plan
            } else {
                RestyleStage::Build
            },
            ..RestylePageState::default()
        };
        save_state(workspace, short_id, &pid, &initial_state)?;
        page_ids.push(pid);
    }

    Ok(page_ids)
}

fn expected_reply_path(short_id: &str, page_id: &str, attempts: u32) -> String {
    format!("{}/reply-a{attempts}.txt", page_dir_rel(short_id, page_id))
}

/// Phase A + B of `workflow_driver(op="next")` for `workflow = "pptx_restyle"`.
pub fn step_restyle(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    page_ids: &[String],
    opts: RestyleRunOptions<'_>,
    limit: Option<usize>,
    exclude_items: &HashSet<String>,
) -> Result<Value> {
    let mut pending: Vec<(String, RestylePageState, String)> = Vec::new();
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
                        process_restyle_reply(
                            workspace,
                            short_id,
                            coordinator,
                            &pid,
                            opts.mode,
                            state,
                            reply_rel,
                            opts.min_score,
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| eyre!("restyle reply thread panicked"))?
                })
                .collect()
        });
        for r in results {
            r?;
        }
    }

    let mut jobs = Vec::new();
    let mut jobs_bytes = 0usize;
    let mut excluded_unfinished = 0usize;
    let mut has_more = false;
    let mut summaries = Vec::with_capacity(page_ids.len());
    let mut all_done = true;

    for pid in page_ids {
        let state = load_state(workspace, short_id, pid);
        let hard_issues = state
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
        summaries.push(json!({
            "id": pid,
            "done": state.done,
            "approved": state.approved,
            "stage": state.stage,
            "turn": state.turn,
            "attempts": state.attempts,
            "hard_issues": hard_issues,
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
            RestyleStage::Plan => {
                let (attachments, prompt) =
                    build_restyle_plan_prompt(&prep, &state, opts.shared_brief);
                json!({
                    "item": pid,
                    "phase": "plan",
                    "role": "judge",
                    "identity": format!("session:restyle-{short_id}-{pid}-planner"),
                    "serial_group": Value::Null,
                    "system_instructions": RESTYLE_PLAN_SYSTEM_PROMPT,
                    "attachments": attachments,
                    "prompt": prompt,
                    "allowed_tools": [],
                    "max_model_calls": 2,
                    "fresh_session": true,
                    "effort": pptx_direct::judge_effort_for(opts.effort),
                    "temperature": opts.temperature,
                    "max_output_tokens": 8192u32,
                    "output_path": output_path,
                    "state_key": format!("restyle:{pid}:plan:a{}", state.attempts)
                })
            }
            RestyleStage::Judge => {
                let (attachments, prompt) = build_restyle_judge_prompt(
                    &prep,
                    &state,
                    opts.shared_brief,
                    opts.min_score,
                    opts.blind_judge,
                );
                let judge_sys = if opts.blind_judge {
                    RESTYLE_BLIND_JUDGE_SYSTEM_PROMPT
                } else {
                    RESTYLE_JUDGE_SYSTEM_PROMPT
                };
                json!({
                    "item": pid,
                    "phase": "judge",
                    "role": "judge",
                    "identity": format!("session:restyle-{short_id}-{pid}-judge"),
                    "serial_group": Value::Null,
                    "system_instructions": judge_sys,
                    "attachments": attachments,
                    "prompt": prompt,
                    "allowed_tools": [],
                    "max_model_calls": 2,
                    "fresh_session": true,
                    "effort": pptx_direct::judge_effort_for(opts.effort),
                    "temperature": opts.temperature,
                    "max_output_tokens": 16384u32,
                    "output_path": output_path,
                    "state_key": format!("restyle:{pid}:judge:a{}", state.attempts)
                })
            }
            RestyleStage::Build | RestyleStage::Repair => {
                let phase = if state.stage == RestyleStage::Build {
                    "build"
                } else {
                    "repair"
                };
                let (sys_prompt, attachments, prompt) = if opts.mode == MODE_CODE {
                    let (att, pr) = build_restyle_code_prompt(
                        workspace,
                        &prep,
                        &state,
                        phase,
                        opts.shared_brief,
                        opts.min_score,
                        opts.author_text_only,
                    );
                    (RESTYLE_CODE_SYSTEM_PROMPT, att, pr)
                } else {
                    let (att, pr) = build_restyle_prompt(
                        workspace,
                        &prep,
                        &state,
                        phase,
                        opts.shared_brief,
                        opts.min_score,
                        opts.author_text_only,
                    );
                    (RESTYLE_SYSTEM_PROMPT, att, pr)
                };
                json!({
                    "item": pid,
                    "phase": phase,
                    "role": "author",
                    "identity": format!("session:restyle-{short_id}-{pid}-author"),
                    "serial_group": Value::Null,
                    "system_instructions": sys_prompt,
                    "attachments": attachments,
                    "prompt": prompt,
                    "allowed_tools": [],
                    "max_model_calls": 2,
                    "fresh_session": true,
                    "effort": pptx_direct::escalate_repair_effort(opts.effort, state.turn),
                    "temperature": opts.temperature,
                    "max_output_tokens": 16384u32,
                    "output_path": output_path,
                    "state_key": format!("restyle:{pid}:{phase}:a{}", state.attempts)
                })
            }
            RestyleStage::Done => continue,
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
            "workflow": "pptx_restyle",
            "min_score": opts.min_score,
            "author_text_only": opts.author_text_only,
            "blind_judge": opts.blind_judge,
            "pages": summaries
        }
    }))
}

fn seed_restyle_author(prep: &RestylePagePrep) -> Value {
    let texts: Vec<Value> = prep
        .source_texts
        .iter()
        .map(|st| {
            let mut item = json!({
                "shape_index": st["shape_index"],
                "box": st["box_pt"],
                "wrap": true,
                "latin_font": "Inter",
                "font": "Noto Sans SC"
            });
            if let Some(sz) = st.get("size_pt").and_then(Value::as_f64) {
                item["size_pt"] = json!(sz);
            }
            if let Some(col) = st.get("color").and_then(Value::as_str) {
                item["color"] = json!(col);
            }
            item
        })
        .collect();
    let mut obj = json!({
        "slide_index": prep.slide_index,
        "texts": texts,
        "shapes": [],
        "artwork": []
    });
    if let Some(bg) = &prep.background {
        obj["background"] = json!(bg);
    } else {
        obj["canvas_color"] = json!("F2F0ED");
    }
    obj
}

fn merge_restyle_author(prev: Value, patch: Value) -> Value {
    let Some(mut base) = prev.as_object().cloned() else {
        return patch;
    };
    let Some(pobj) = patch.as_object() else {
        return Value::Object(base);
    };
    if let Some(c) = pobj.get("canvas_color") {
        if c.is_null() {
            base.remove("canvas_color");
        } else if let Some(cs) = c.as_str() {
            base.insert("canvas_color".into(), json!(cs));
        }
    }
    if let Some(psb) = pobj
        .get("preserve_source_background")
        .and_then(Value::as_bool)
    {
        base.insert("preserve_source_background".into(), json!(psb));
    }
    if let Some(bg) = pobj.get("background") {
        if bg.is_null() {
            base.remove("background");
        } else if bg.is_string() {
            base.insert("background".into(), bg.clone());
        }
    }
    // Merge `texts` by `shape_index`.
    if let Some(full) = pobj.get("texts").and_then(Value::as_array) {
        base.insert("texts".into(), Value::Array(full.clone()));
    } else if let Some(ups) = pobj.get("upsert_texts").and_then(Value::as_array) {
        let mut cur = base
            .get("texts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in ups {
            let Some(iobj) = item.as_object() else {
                continue;
            };
            let idx = iobj.get("shape_index").and_then(Value::as_u64);
            if let Some(idx) = idx
                && let Some(existing) = cur
                    .iter_mut()
                    .find(|v| v.get("shape_index").and_then(Value::as_u64) == Some(idx))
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
            cur.push(item.clone());
        }
        base.insert("texts".into(), Value::Array(cur));
    }
    // Merge `shapes` & `artwork` by `id`.
    for (key, up_key, rm_key) in [
        ("shapes", "upsert_shapes", "remove_shapes"),
        ("artwork", "upsert_artwork", "remove_artwork"),
    ] {
        if let Some(full) = pobj.get(key).and_then(Value::as_array) {
            base.insert(key.into(), Value::Array(full.clone()));
        } else if pobj.contains_key(up_key) || pobj.contains_key(rm_key) {
            let rm: BTreeSet<String> = pobj
                .get(rm_key)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut cur = base
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            cur.retain(|v| {
                v.get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !rm.contains(id))
            });
            if let Some(ups) = pobj.get(up_key).and_then(Value::as_array) {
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
                            cur.retain(|v| v.get("id").and_then(Value::as_str) != Some(id));
                        }
                        continue;
                    }
                    if let Some(id) = id
                        && let Some(ex) = cur
                            .iter_mut()
                            .find(|v| v.get("id").and_then(Value::as_str) == Some(id))
                        && let Some(eobj) = ex.as_object_mut()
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
                    cur.push(item.clone());
                }
            }
            base.insert(key.into(), Value::Array(cur));
        }
    }
    Value::Object(base)
}

#[allow(clippy::too_many_arguments)]
fn process_restyle_reply(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    page_id: &str,
    mode: &str,
    mut state: RestylePageState,
    reply_rel: String,
    min_score: u8,
) -> Result<()> {
    let raw = fs::read_to_string(workspace.join(&reply_rel))
        .wrap_err_with(|| format!("read `{reply_rel}`"))?;
    let attempt = state.attempts;
    state.attempts += 1;
    state.consumed_outputs.push(reply_rel);

    if state.stage == RestyleStage::Plan {
        return process_restyle_plan_reply(workspace, short_id, page_id, state, &raw);
    }
    if state.stage == RestyleStage::Judge {
        return process_restyle_judge_reply(workspace, short_id, page_id, state, &raw, min_score);
    }

    let prep = load_prep(workspace, short_id, page_id)?;
    let dir_rel = page_dir_rel(short_id, page_id);
    let author_phase = if state.stage == RestyleStage::Build {
        "build"
    } else {
        "repair"
    };

    let (merged, author_rel_opt) = if mode == MODE_CODE {
        let code = match extract_rust_source(&raw).and_then(|src| {
            validate_restyle_rust_source(&src)?;
            Ok(src)
        }) {
            Ok(c) => c,
            Err(err) => {
                state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
                if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                    state.done = true;
                    state.stage = RestyleStage::Done;
                }
                return save_state(workspace, short_id, page_id, &state);
            }
        };
        let code_dir_rel = format!("{dir_rel}/code-a{attempt}");
        let code_file_rel = format!("{code_dir_rel}/build_slide.rs");
        fs::create_dir_all(workspace.join(&code_dir_rel))?;
        fs::write(workspace.join(&code_file_rel), &code)?;
        state.last_code_path = Some(code_file_rel);

        let parsed = match compile_and_run_restyle_code(workspace, &prep, &code_dir_rel) {
            Ok(v) => v,
            Err(err) => {
                state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
                if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                    state.done = true;
                    state.stage = RestyleStage::Done;
                }
                return save_state(workspace, short_id, page_id, &state);
            }
        };
        (parsed, None)
    } else {
        let parsed = match pptx_direct::extract_json_object(&raw) {
            Ok(v) => v,
            Err(err) => {
                state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
                if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                    state.done = true;
                    state.stage = RestyleStage::Done;
                }
                return save_state(workspace, short_id, page_id, &state);
            }
        };
        for issue in pptx_direct::extract_harness_issues(&parsed) {
            state.harness_issues.push(json!({
                "attempt": attempt,
                "role": "author",
                "phase": author_phase,
                "issue": issue
            }));
        }
        let prev = state
            .last_author_path
            .as_deref()
            .and_then(|p| fs::read(workspace.join(p)).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| seed_restyle_author(&prep));
        let merged = merge_restyle_author(prev, parsed);
        let author_rel = format!("{dir_rel}/author-a{attempt}.json");
        fs::write(
            workspace.join(&author_rel),
            serde_json::to_vec_pretty(&merged)?,
        )?;
        (merged, Some(author_rel))
    };

    let slide_spec = normalize_slide_spec(workspace, &prep, &merged);

    let slide_spec_rel = format!("{dir_rel}/slide-spec-a{attempt}.json");
    let single_restyle_rel = format!("{dir_rel}/restyle-a{attempt}.json");
    fs::write(
        workspace.join(&slide_spec_rel),
        serde_json::to_vec_pretty(&slide_spec)?,
    )?;
    fs::write(
        workspace.join(&single_restyle_rel),
        serde_json::to_vec_pretty(&json!({
            "units": "pt",
            "strict_text_preservation": true,
            "slides": [slide_spec]
        }))?,
    )?;

    let out_pptx_rel = format!("{dir_rel}/preview-a{attempt}.pptx");
    let blank_pptx_rel = format!("{dir_rel}/blank-a{attempt}.pptx");
    let render_dir_rel = format!("{dir_rel}/render-a{attempt}");
    let compare_jpg_rel = format!("{dir_rel}/compare-a{attempt}.jpg");
    let mut restyle_req = json!({
        "action": "restyle",
        "source": prep.source_pptx,
        "spec": single_restyle_rel,
        "output": out_pptx_rel,
        "blank_output": blank_pptx_rel,
        "render_dir": render_dir_rel,
        "render_pages": [prep.slide_index],
        "width": PREVIEW_WIDTH,
        "compact": true
    });
    if prep.has_external_reference && !prep.ref_path.is_empty() {
        restyle_req["reference"] = json!(prep.ref_path);
        restyle_req["compare_jpg"] = json!(compare_jpg_rel);
    }
    let built = match pptx_bridge::run_pptx_tool(workspace, restyle_req, Some(coordinator)) {
        Ok(v) if v["tool_success"] != false => v,
        Ok(v) => {
            state.last_error = Some(truncate_str(&v.to_string(), MAX_ERROR_CHARS));
            if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                state.done = true;
                state.stage = RestyleStage::Done;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
        Err(err) => {
            state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
            if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                state.done = true;
                state.stage = RestyleStage::Done;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
    };
    let truncated_vec_paths = built["vectorize_truncated_paths"].as_u64().unwrap_or(0);
    let engine_audit_opt = built
        .get("audits")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned();
    let compare_opt = built
        .get("compare_jpg")
        .and_then(Value::as_str)
        .filter(|rel| workspace.join(rel).is_file())
        .map(str::to_string);
    let engine_vdiff = built.get("visual_diff").filter(|v| v.is_object()).cloned();

    let slide_png = workspace.join(format!(
        "{render_dir_rel}/slide-{:03}.png",
        prep.slide_index
    ));
    let render_jpg_rel = format!("{dir_rel}/render-a{attempt}.jpg");
    let diff_jpg_rel = format!("{dir_rel}/diff-a{attempt}.jpg");
    let mut diff_opt = None;
    let mut visual_diff_val = engine_vdiff;
    let sw_u = prep.slide_size_pt[0].round().max(1.0) as u32;
    let sh_u = prep.slide_size_pt[1].round().max(1.0) as u32;
    if slide_png.is_file() {
        let render_rgb = image::open(&slide_png)?.to_rgb8();
        pptx_direct::save_ruler_overlay_jpeg(
            &render_rgb,
            &workspace.join(&render_jpg_rel),
            PREVIEW_WIDTH,
            sw_u,
            sh_u,
        )?;
        if prep.has_external_reference
            && !prep.ref_path.is_empty()
            && let Ok(ref_img) = image::open(workspace.join(&prep.ref_path))
        {
            let bg_rgb = slide_spec
                .get("canvas_color")
                .and_then(Value::as_str)
                .and_then(pptx_direct::parse_hex_rgb)
                .unwrap_or([242, 240, 237]);
            let (diff_rgb, diff_json) = pptx_direct::compute_visual_diff(
                &ref_img.to_rgb8(),
                &render_rgb,
                sw_u,
                sh_u,
                bg_rgb,
            );
            pptx_direct::save_ruler_overlay_jpeg(
                &diff_rgb,
                &workspace.join(&diff_jpg_rel),
                PREVIEW_WIDTH,
                sw_u,
                sh_u,
            )?;
            diff_opt = Some(diff_jpg_rel);
            if visual_diff_val.is_none() {
                visual_diff_val = Some(diff_json);
            }
        }
    }

    let blank_render_dir = format!("{dir_rel}/blank-render-a{attempt}");
    let _ = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "render",
            "input": blank_pptx_rel,
            "output": blank_render_dir,
            "width": PREVIEW_WIDTH,
            "page_numbers": [prep.slide_index]
        }),
        Some(coordinator),
    );
    let blank_png = workspace.join(format!(
        "{blank_render_dir}/slide-{:03}.png",
        prep.slide_index
    ));
    let blank_jpg_rel = format!("{dir_rel}/blank-a{attempt}.jpg");
    let blank_opt = if blank_png.is_file() {
        let img = image::open(&blank_png)?;
        pptx_direct::save_jpeg_preview(&img, &workspace.join(&blank_jpg_rel), PREVIEW_WIDTH)?;
        Some(blank_jpg_rel)
    } else {
        None
    };

    let has_engine_blank_audit = engine_audit_opt
        .as_ref()
        .and_then(|e| e.get("blank_ink_collisions"))
        .is_some();
    let mut qa = run_restyle_qa(workspace, &prep, &slide_spec, has_engine_blank_audit);
    if let Some(eng) = &engine_audit_opt {
        merge_engine_audits_into_qa(&mut qa, eng);
    }
    if truncated_vec_paths > 0
        && let Some(warnings) = qa.get_mut("warnings").and_then(Value::as_array_mut)
    {
        warnings.push(json!({
            "code": "VECTORIZE_TRUNCATED",
            "truncated_paths": truncated_vec_paths,
            "detail": "vtracer truncated fine paths; set `vectorize: false` for technical line-art so transparent PNG keeps every line razor-sharp."
        }));
    }

    state.turn += 1;
    state.last_error = None;
    if let Some(ar) = author_rel_opt {
        state.last_author_path = Some(ar);
    }
    state.last_slide_spec_path = Some(slide_spec_rel);
    state.last_render_jpg = Some(render_jpg_rel);
    state.last_compare_jpg = compare_opt;
    state.last_diff_jpg = diff_opt;
    state.last_blank_jpg = blank_opt;
    state.last_visual_diff = visual_diff_val;
    state.last_engine_audits = engine_audit_opt;
    state.last_qa = Some(qa);

    // Every completed restyle build goes to the independent visual judge (never self-approved).
    if state.attempts >= MAX_ATTEMPTS {
        state.done = true;
        state.approved = false;
        state.stage = RestyleStage::Done;
    } else {
        state.stage = RestyleStage::Judge;
    }

    save_state(workspace, short_id, page_id, &state)
}

fn process_restyle_plan_reply(
    workspace: &Path,
    short_id: &str,
    page_id: &str,
    mut state: RestylePageState,
    raw: &str,
) -> Result<()> {
    let parsed = match pptx_direct::extract_json_object(raw) {
        Ok(v) => v,
        Err(err) => {
            state.last_error = Some(truncate_str(
                &format!("plan JSON parse error: {err:#}"),
                MAX_ERROR_CHARS,
            ));
            if state.attempts >= MAX_ATTEMPTS {
                state.done = true;
                state.approved = false;
                state.stage = RestyleStage::Done;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
    };
    let notes = parsed
        .get("layout_notes")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if notes.is_none() {
        state.last_error = Some("plan reply missing non-empty `layout_notes` string".into());
        if state.attempts >= MAX_ATTEMPTS {
            state.done = true;
            state.approved = false;
            state.stage = RestyleStage::Done;
        }
        return save_state(workspace, short_id, page_id, &state);
    }
    state.planned_cluster_labels = parsed
        .get("cluster_labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .collect()
        })
        .unwrap_or_default();
    state.planned_layout_notes = notes;
    state.last_error = None;
    state.stage = RestyleStage::Build;
    save_state(workspace, short_id, page_id, &state)
}

fn process_restyle_judge_reply(
    workspace: &Path,
    short_id: &str,
    page_id: &str,
    mut state: RestylePageState,
    raw: &str,
    min_score: u8,
) -> Result<()> {
    let parsed = match pptx_direct::extract_json_object(raw) {
        Ok(v) => v,
        Err(err) => {
            state.last_error = Some(truncate_str(
                &format!("judge JSON parse error: {err:#}"),
                MAX_ERROR_CHARS,
            ));
            if state.attempts >= MAX_ATTEMPTS {
                state.done = true;
                state.approved = false;
                state.stage = RestyleStage::Done;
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
            state.stage = RestyleStage::Done;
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
    for issue in pptx_direct::extract_harness_issues(&parsed) {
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
        state.stage = RestyleStage::Done;
    } else if state.turn >= MAX_BUILD_ROUNDS || state.attempts >= MAX_ATTEMPTS {
        state.approved = false;
        state.done = true;
        state.stage = RestyleStage::Done;
    } else {
        state.stage = RestyleStage::Repair;
    }

    save_state(workspace, short_id, page_id, &state)
}

fn normalize_slide_spec(workspace: &Path, prep: &RestylePagePrep, author: &Value) -> Value {
    let [sw, sh] = prep.slide_size_pt;
    let mut out = Map::new();
    out.insert("slide_index".into(), json!(prep.slide_index));
    if let Some(bg) = author
        .get("background")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("background".into(), json!(bg));
    } else if let Some(bg) = &prep.background {
        out.insert("background".into(), json!(bg));
    }
    let has_bg = out.contains_key("background");
    if !has_bg
        && let Some(cc) = author
            .get("canvas_color")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        out.insert(
            "canvas_color".into(),
            json!(pptx_direct::normalize_hex_color(cc)),
        );
    }
    if !has_bg
        && author
            .get("preserve_source_background")
            .and_then(Value::as_bool)
            == Some(true)
    {
        out.insert("preserve_source_background".into(), json!(true));
    }

    // Sanitize native shapes via the shared `pptx_direct` normalizer (lines, negative dims,
    // `fill:"none"` priority, `path` strings/arrays/objects, `repeat` expansion, `radius` alias).
    let mut used_shape_ids = BTreeSet::new();
    let clean_shapes = author
        .get("shapes")
        .and_then(Value::as_array)
        .map(|shapes| {
            pptx_direct::normalize_native_shapes(shapes, sw, sh, false, 1.0, &mut used_shape_ids)
        })
        .unwrap_or_default();
    out.insert("shapes".into(), Value::Array(clean_shapes));

    // Sanitize artwork entries against `RestyleArtwork`'s strict schema, snapping `crop_pt`
    // against connected ink in `source_png` so detailed line-art icons never get clipped.
    let mut clean_art = Vec::new();
    if let Some(art) = author.get("artwork").and_then(Value::as_array) {
        let src_rgb_opt = (!art.is_empty() && !prep.source_png.is_empty())
            .then(|| {
                image::open(workspace.join(&prep.source_png))
                    .ok()
                    .map(|img| img.to_rgb8())
            })
            .flatten();
        let src_text_boxes: Vec<[f64; 4]> = prep
            .source_texts
            .iter()
            .filter_map(|st| {
                let a = st["box_pt"].as_array().filter(|a| a.len() == 4)?;
                Some([
                    a[0].as_f64()?,
                    a[1].as_f64()?,
                    a[2].as_f64()?,
                    a[3].as_f64()?,
                ])
            })
            .collect();
        for (idx, aval) in art.iter().enumerate() {
            let Some(aobj) = aval.as_object() else {
                continue;
            };
            let Some(image) = aobj
                .get("image")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(raw_box) = aobj
                .get("box")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 4)
            else {
                continue;
            };
            let (Some(x), Some(y), Some(w), Some(h)) = (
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
            let mut bx = x.clamp(0.0, (sw - 1.0).max(0.0));
            let mut by = y.clamp(0.0, (sh - 1.0).max(0.0));
            let mut bw = w.min(sw - bx).max(1.0);
            let mut bh = h.min(sh - by).max(1.0);
            let id = aobj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("art{:02}", idx + 1));
            let mut item = Map::new();
            item.insert("id".into(), json!(id));
            item.insert("image".into(), json!(image));
            if let Some(cp) = aobj.get("crop_px").and_then(Value::as_array)
                && cp.len() == 4
            {
                let vals: Vec<u64> = cp.iter().filter_map(Value::as_u64).collect();
                if vals.len() == 4 {
                    item.insert("crop_px".into(), json!(vals));
                }
            } else if let Some(cpt) = aobj.get("crop_pt").and_then(Value::as_array)
                && cpt.len() == 4
            {
                let vals: Vec<f64> = cpt
                    .iter()
                    .filter_map(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .collect();
                if vals.len() == 4 && vals[2] > 0.0 && vals[3] > 0.0 {
                    let cx = vals[0].clamp(0.0, (sw - 1.0).max(0.0));
                    let cy = vals[1].clamp(0.0, (sh - 1.0).max(0.0));
                    let cw = vals[2].min(sw - cx).max(1.0);
                    let ch = vals[3].min(sh - cy).max(1.0);
                    let snapped = if image == prep.source_png
                        && let Some(src_rgb) = &src_rgb_opt
                    {
                        snap_crop_pt_to_ink(src_rgb, sw, sh, [cx, cy, cw, ch], &src_text_boxes)
                    } else {
                        [cx, cy, cw, ch]
                    };
                    // If placement was 1:1 with the source crop, keep placement synced so
                    // expanding to the full icon never squashes or distorts aspect ratio.
                    if (bx - cx).abs() <= 16.0
                        && (by - cy).abs() <= 16.0
                        && (bw - cw).abs() <= 20.0
                        && (bh - ch).abs() <= 20.0
                    {
                        bx = snapped[0];
                        by = snapped[1];
                        bw = snapped[2];
                        bh = snapped[3];
                    }
                    item.insert("crop_pt".into(), json!(snapped));
                    // Automatically exclude any overlapping source text boxes inside the crop so
                    // residual glyphs in grouped/rasterized source art never cause duplicate ghost text.
                    let mut exclude_pt: Vec<[f64; 4]> = Vec::new();
                    if image == prep.source_png {
                        for &tb in &src_text_boxes {
                            let ix = (tb[0] + tb[2]).min(snapped[0] + snapped[2])
                                - tb[0].max(snapped[0]);
                            let iy = (tb[1] + tb[3]).min(snapped[1] + snapped[3])
                                - tb[1].max(snapped[1]);
                            if ix > 1.0 && iy > 1.0 {
                                exclude_pt.push(tb);
                            }
                        }
                    }
                    if let Some(extra_ex) = aobj.get("exclude_pt").and_then(Value::as_array) {
                        for ev in extra_ex {
                            if let Some(ea) = ev.as_array().filter(|a| a.len() == 4)
                                && let (Some(ex), Some(ey), Some(ew), Some(eh)) = (
                                    ea[0].as_f64(),
                                    ea[1].as_f64(),
                                    ea[2].as_f64(),
                                    ea[3].as_f64(),
                                )
                                && [ex, ey, ew, eh].iter().all(|v| v.is_finite())
                                && ew > 0.0
                                && eh > 0.0
                            {
                                exclude_pt.push([ex, ey, ew, eh]);
                            }
                        }
                    }
                    if !exclude_pt.is_empty() {
                        item.insert("exclude_pt".into(), json!(exclude_pt));
                    }
                }
            }
            item.insert("box".into(), json!([bx, by, bw, bh]));
            if let Some(rot) = aobj
                .get("rotation")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && v.abs() < 360.0)
            {
                item.insert("rotation".into(), json!(rot));
            }
            if let Some(z) = aobj.get("z").and_then(Value::as_i64) {
                item.insert("z".into(), json!(z.clamp(-1000, 1000)));
            }
            if let Some(tb) = aobj.get("transparent_bg").and_then(Value::as_bool) {
                item.insert("transparent_bg".into(), json!(tb));
            }
            if let Some(vec_val) = aobj.get("vectorize")
                && !vec_val.is_null()
            {
                item.insert("vectorize".into(), vec_val.clone());
            }
            clean_art.push(Value::Object(item));
        }
    }
    out.insert("artwork".into(), Value::Array(clean_art));

    // Sanitize text placements by `shape_index`, keeping ONLY valid source indices and
    // auto-preserving any source text shape accidentally omitted by the author.
    let valid_source: std::collections::BTreeMap<u64, &Value> = prep
        .source_texts
        .iter()
        .filter_map(|st| st["shape_index"].as_u64().map(|i| (i, st)))
        .collect();
    let mut by_idx: std::collections::BTreeMap<u64, Map<String, Value>> =
        std::collections::BTreeMap::new();
    if let Some(texts) = author.get("texts").and_then(Value::as_array) {
        for tval in texts {
            let Some(tobj) = tval.as_object() else {
                continue;
            };
            let Some(idx) = tobj.get("shape_index").and_then(Value::as_u64) else {
                continue;
            };
            let Some(src) = valid_source.get(&idx) else {
                continue;
            };
            let raw_box = tobj
                .get("box")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 4)
                .or_else(|| src["box_pt"].as_array().filter(|a| a.len() == 4));
            let Some(rb) = raw_box else { continue };
            let (Some(mut x), Some(mut y), Some(mut w), Some(mut h)) = (
                rb[0].as_f64(),
                rb[1].as_f64(),
                rb[2].as_f64(),
                rb[3].as_f64(),
            ) else {
                continue;
            };
            if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
                continue;
            }
            x = x.clamp(0.0, (sw - 2.0).max(0.0));
            y = y.clamp(0.0, (sh - 2.0).max(0.0));
            w = w.min(sw - x).max(2.0);
            h = h.min(sh - y).max(2.0);

            let mut item = Map::new();
            item.insert("shape_index".into(), json!(idx));
            item.insert("box".into(), json!([x, y, w, h]));
            if let Some(sz) = tobj
                .get("size_pt")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
            {
                item.insert("size_pt".into(), json!(sz.clamp(5.0, 200.0)));
            }
            if let Some(ps) = tobj.get("para_sizes_pt").and_then(Value::as_array) {
                let sizes: Vec<f64> = ps
                    .iter()
                    .filter_map(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|v| v.clamp(5.0, 200.0))
                    .collect();
                if !sizes.is_empty() {
                    item.insert("para_sizes_pt".into(), json!(sizes));
                }
            }
            if let Some(c) = tobj.get("color").and_then(Value::as_str) {
                item.insert("color".into(), json!(pptx_direct::normalize_hex_color(c)));
            }
            if let Some(pc) = tobj.get("para_colors").and_then(Value::as_array) {
                let cols: Vec<String> = pc
                    .iter()
                    .filter_map(Value::as_str)
                    .map(pptx_direct::normalize_hex_color)
                    .collect();
                if !cols.is_empty() {
                    item.insert("para_colors".into(), json!(cols));
                }
            }
            if let Some(pb) = tobj.get("para_bolds").and_then(Value::as_array) {
                let bolds: Vec<bool> = pb.iter().filter_map(Value::as_bool).collect();
                if !bolds.is_empty() {
                    item.insert("para_bolds".into(), json!(bolds));
                }
            }
            if let Some(ec) = tobj.get("emphasis_color").and_then(Value::as_str) {
                item.insert(
                    "emphasis_color".into(),
                    json!(pptx_direct::normalize_hex_color(ec)),
                );
            }
            for bk in ["bold", "italic", "wrap"] {
                if let Some(b) = tobj.get(bk).and_then(Value::as_bool) {
                    item.insert(bk.into(), json!(b));
                }
            }
            // Prevent multi-line body paragraphs from shooting horizontally across columns
            // when an author mistakenly leaves or emits `wrap: false`.
            let src_text = src["text"].as_str().unwrap_or("");
            let eff_sz = item
                .get("size_pt")
                .and_then(Value::as_f64)
                .or_else(|| src["size_pt"].as_f64())
                .unwrap_or(11.0);
            let est_w = estimate_text_pt_width(src_text, eff_sz);
            if src_text.contains('\n')
                || (src_text.chars().count() >= 14 && est_w > w * 1.12 && h >= eff_sz * 1.55)
            {
                item.insert("wrap".into(), json!(true));
            }
            if let Some(f) = tobj.get("font").and_then(Value::as_str) {
                item.insert("font".into(), json!(pptx_direct::normalize_font_name(f)));
            }
            if let Some(lf) = tobj.get("latin_font").and_then(Value::as_str) {
                item.insert(
                    "latin_font".into(),
                    json!(pptx_direct::normalize_font_name(lf)),
                );
            } else if item.contains_key("font") {
                item.insert("latin_font".into(), json!("Inter"));
            }
            if let Some(al) = tobj
                .get("align")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .filter(|a| matches!(a.as_str(), "left" | "center" | "right" | "justify"))
            {
                item.insert("align".into(), json!(al));
            }
            if let Some(an) = tobj
                .get("anchor")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .filter(|a| matches!(a.as_str(), "top" | "middle" | "bottom"))
            {
                item.insert("anchor".into(), json!(an));
            }
            if let Some(rot) = tobj
                .get("rotation")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && v.abs() < 360.0)
            {
                item.insert("rotation".into(), json!(rot));
            }
            if let Some(ls) = tobj
                .get("line_spacing")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 5.0)
            {
                item.insert("line_spacing".into(), json!(ls));
            }
            by_idx.insert(idx, item);
        }
    }
    for (&idx, src) in &valid_source {
        if !by_idx.contains_key(&idx)
            && let Some(rb) = src["box_pt"].as_array().filter(|a| a.len() == 4)
        {
            let mut item = Map::new();
            item.insert("shape_index".into(), json!(idx));
            item.insert("box".into(), Value::Array(rb.clone()));
            item.insert("wrap".into(), json!(true));
            item.insert("latin_font".into(), json!("Inter"));
            item.insert("font".into(), json!("Noto Sans SC"));
            by_idx.insert(idx, item);
        }
    }
    let clean_texts: Vec<Value> = by_idx.into_values().map(Value::Object).collect();
    out.insert("texts".into(), Value::Array(clean_texts));
    Value::Object(out)
}

fn run_restyle_qa(
    workspace: &Path,
    prep: &RestylePagePrep,
    slide_spec: &Value,
    has_engine_blank_audit: bool,
) -> Value {
    let [sw, sh] = prep.slide_size_pt;
    let texts = slide_spec["texts"].as_array().cloned().unwrap_or_default();
    let mut hard_issues = Vec::new();
    let mut boxes: Vec<(u64, [f64; 4])> = Vec::new();
    for t in &texts {
        let idx = t["shape_index"].as_u64().unwrap_or(0);
        let Some(a) = t["box"].as_array().filter(|a| a.len() == 4) else {
            continue;
        };
        let b = [
            a[0].as_f64().unwrap_or(0.0),
            a[1].as_f64().unwrap_or(0.0),
            a[2].as_f64().unwrap_or(0.0),
            a[3].as_f64().unwrap_or(0.0),
        ];
        if b[0] < -1.0 || b[1] < -1.0 || b[0] + b[2] > sw + 1.0 || b[1] + b[3] > sh + 1.0 {
            hard_issues.push(json!({ "code": "OFF_CANVAS", "shape_index": idx, "box": b }));
        }
        boxes.push((idx, b));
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
                if inter / min_a > 0.35 {
                    hard_issues.push(json!({
                        "code": "TEXT_OVERLAP",
                        "shape_indices": [id1, id2],
                        "overlap_pct": ((inter / min_a) * 100.0).round()
                    }));
                }
            }
        }
    }
    // Check connectors/paths (glyph-core segment clip with opaque pill z-shield),
    // horizontal bars/swatches overlapping text, and card/frame borders slicing across text.
    if let Some(shapes) = slide_spec["shapes"].as_array() {
        let slide_area = (sw * sh).max(1.0);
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
                Some((idx, sh["z"].as_i64().unwrap_or(-10), b))
            })
            .collect();

        for (s_idx, sh) in shapes.iter().enumerate() {
            let sid = sh["id"].as_str().unwrap_or("shape");
            let preset = sh["preset"].as_str().unwrap_or("rect");
            let Some(sa) = sh["box"].as_array().filter(|a| a.len() == 4) else {
                continue;
            };
            let sb = [
                sa[0].as_f64().unwrap_or(0.0),
                sa[1].as_f64().unwrap_or(0.0),
                sa[2].as_f64().unwrap_or(0.0),
                sa[3].as_f64().unwrap_or(0.0),
            ];
            let path_str = sh.get("path").and_then(Value::as_str);
            let is_filled = sh["color"]
                .as_str()
                .is_some_and(|c| !c.eq_ignore_ascii_case("none"));
            let is_connector = (path_str.is_some()
                && (!is_filled || sh.get("border_color").is_some()))
                || matches!(
                    preset,
                    "line" | "straightConnector1" | "bentConnector3" | "curvedConnector3"
                );
            if is_connector {
                let conn_z = sh["z"].as_i64().unwrap_or(-10);
                let rot = sh["rotation"].as_f64().unwrap_or(0.0);
                let path_segs = path_str
                    .map(|p| pptx_direct::path_to_canvas_segments(p, sb, rot))
                    .filter(|segs| !segs.is_empty());
                for &(tid, tb) in &boxes {
                    let shielded = opaque_shields.iter().any(|&(sh_idx, sh_z, sh_b)| {
                        if sh_idx == s_idx || (sh_z, sh_idx) <= (conn_z, s_idx) {
                            return false;
                        }
                        let ix = (sh_b[0] + sh_b[2]).min(tb[0] + tb[2]) - sh_b[0].max(tb[0]);
                        let iy = (sh_b[1] + sh_b[3]).min(tb[1] + tb[3]) - sh_b[1].max(tb[1]);
                        ix > 0.0 && iy > 0.0 && (ix * iy) / (tb[2] * tb[3]).max(1.0) >= 0.85
                    });
                    if shielded {
                        continue;
                    }
                    let hits = if let Some(segs) = &path_segs {
                        let inset_x = 3.0f64.min(tb[2] * 0.15);
                        let inset_y = 4.5f64.min(tb[3] * 0.26);
                        let inner = [
                            tb[0] + inset_x,
                            tb[1] + inset_y,
                            (tb[2] - 2.0 * inset_x).max(1.0),
                            (tb[3] - 2.0 * inset_y).max(1.0),
                        ];
                        let inside_len: f64 = segs
                            .iter()
                            .map(|&(p0, p1)| pptx_direct::segment_rect_clipped_len(p0, p1, inner))
                            .sum();
                        inside_len > 10.0
                    } else {
                        let ix = (sb[0] + sb[2]).min(tb[0] + tb[2] - 3.0) - sb[0].max(tb[0] + 3.0);
                        let iy = (sb[1] + sb[3]).min(tb[1] + tb[3] - 3.0) - sb[1].max(tb[1] + 3.0);
                        (ix > 10.0 && iy > 2.5) || (iy > 10.0 && ix > 2.5)
                    };
                    if hits {
                        hard_issues.push(json!({
                            "code": "CONNECTOR_HITS_TEXT",
                            "shape_id": sid,
                            "shape_index": tid,
                            "shape_box": sb,
                            "text_box": tb
                        }));
                    }
                }
                continue;
            }
            if is_filled && matches!(preset, "rect" | "roundRect") {
                let sx0 = sb[0];
                let sy0 = sb[1];
                let sx1 = sb[0] + sb[2];
                let sy1 = sb[1] + sb[3];
                let is_swatch = sb[2] <= 18.0 && sb[3] <= 18.0;
                let is_hbar = sb[2] >= 18.0 && sb[3] >= 4.0 && sb[3] <= 40.0 && sb[2] <= 520.0;
                if is_swatch || is_hbar {
                    for &(tid, tb) in &boxes {
                        let tx0 = tb[0];
                        let ty0 = tb[1];
                        let tx1 = tb[0] + tb[2];
                        let ty1 = tb[1] + tb[3];
                        let ix = sx1.min(tx1) - sx0.max(tx0);
                        let iy = sy1.min(ty1) - sy0.max(ty0);
                        if is_swatch && tb[2] >= 25.0 && ix > 1.0 && iy > 2.5 {
                            hard_issues.push(json!({
                                "code": "BAR_OVERLAPS_TEXT",
                                "shape_id": sid,
                                "shape_index": tid
                            }));
                        } else if is_hbar && iy > 4.0 && ix > 7.0 {
                            let pokes_right = tx0 < sx1 - 6.0 && tx1 > sx1 + 7.0;
                            let pokes_left = tx0 < sx0 - 7.0 && tx1 > sx0 + 6.0;
                            if pokes_right || pokes_left {
                                hard_issues.push(json!({
                                    "code": "BAR_OVERLAPS_TEXT",
                                    "shape_id": sid,
                                    "shape_index": tid
                                }));
                            }
                        }
                    }
                }
            }
            if sb[2] < 48.0 || sb[3] < 20.0 {
                continue;
            }
            let sx0 = sb[0];
            let sy0 = sb[1];
            let sx1 = sb[0] + sb[2];
            let sy1 = sb[1] + sb[3];
            let has_border = sh.get("border_color").and_then(Value::as_str).is_some();
            for &(tid, tb) in &boxes {
                let tx0 = tb[0];
                let ty0 = tb[1];
                let tx1 = tb[0] + tb[2];
                let ty1 = tb[1] + tb[3];
                let ix = sx1.min(tx1) - sx0.max(tx0);
                let iy = sy1.min(ty1) - sy0.max(ty0);
                if ix >= 14.0 {
                    if sy0 > ty0 + 3.0 && sy0 < ty1 - 3.0 {
                        hard_issues.push(json!({
                            "code": "SHAPE_EDGE_CUTS_TEXT",
                            "shape_id": sid,
                            "shape_index": tid,
                            "edge": "top"
                        }));
                    } else if sy1 > ty0 + 3.0 && sy1 < ty1 - 3.0 {
                        hard_issues.push(json!({
                            "code": "SHAPE_EDGE_CUTS_TEXT",
                            "shape_id": sid,
                            "shape_index": tid,
                            "edge": "bottom"
                        }));
                    }
                }
                if has_border && iy >= 8.0 {
                    if sx0 > tx0 + 6.0 && sx0 < tx1 - 6.0 {
                        hard_issues.push(json!({
                            "code": "SHAPE_EDGE_CUTS_TEXT",
                            "shape_id": sid,
                            "shape_index": tid,
                            "edge": "left"
                        }));
                    } else if sx1 > tx0 + 6.0 && sx1 < tx1 - 6.0 {
                        hard_issues.push(json!({
                            "code": "SHAPE_EDGE_CUTS_TEXT",
                            "shape_id": sid,
                            "shape_index": tid,
                            "edge": "right"
                        }));
                    }
                }
            }
        }
    }
    // When a blank background plate with pre-drawn line-art is attached and the pure-Rust
    // engine audit has not already emitted `blank_ink_collisions`, flag text boxes that
    // sit directly on top of dark line-art strokes in the background plate.
    if !has_engine_blank_audit
        && let Some(bg_rel) = &prep.background
        && let Ok(img) = image::open(workspace.join(bg_rel))
    {
        let rgb = img.to_rgb8();
        let (iw, ih) = rgb.dimensions();
        if iw >= 32 && ih >= 32 {
            // Estimate paper background color from 4 corners.
            let corners = [
                rgb.get_pixel(4, 4).0,
                rgb.get_pixel(iw - 5, 4).0,
                rgb.get_pixel(4, ih - 5).0,
                rgb.get_pixel(iw - 5, ih - 5).0,
            ];
            let bg_r = corners.iter().map(|c| i32::from(c[0])).sum::<i32>() / 4;
            let bg_g = corners.iter().map(|c| i32::from(c[1])).sum::<i32>() / 4;
            let bg_b = corners.iter().map(|c| i32::from(c[2])).sum::<i32>() / 4;
            let sx = f64::from(iw) / sw.max(1.0);
            let sy = f64::from(ih) / sh.max(1.0);
            for &(tid, tb) in &boxes {
                let x0 = ((tb[0] * sx).floor().max(0.0) as u32).min(iw - 1);
                let y0 = ((tb[1] * sy).floor().max(0.0) as u32).min(ih - 1);
                let x1 = (((tb[0] + tb[2]) * sx).ceil().max(1.0) as u32).min(iw);
                let y1 = (((tb[1] + tb[3]) * sy).ceil().max(1.0) as u32).min(ih);
                if x1 <= x0 + 4 || y1 <= y0 + 4 {
                    continue;
                }
                let mut total = 0u32;
                let mut ink = 0u32;
                for y in (y0..y1).step_by(2) {
                    for x in (x0..x1).step_by(2) {
                        total += 1;
                        let p = rgb.get_pixel(x, y).0;
                        let dist = (i32::from(p[0]) - bg_r).abs()
                            + (i32::from(p[1]) - bg_g).abs()
                            + (i32::from(p[2]) - bg_b).abs();
                        if dist > 95 {
                            ink += 1;
                        }
                    }
                }
                if total > 0 && (f64::from(ink) / f64::from(total)) > 0.045 {
                    hard_issues.push(json!({
                        "code": "TEXT_COVERS_BG_ART",
                        "shape_index": tid,
                        "box": tb,
                        "bg_ink_pct": ((f64::from(ink) / f64::from(total)) * 1000.0).round() / 10.0,
                        "fix": "Move this text box to match its EXACT clean position in Image (1) so it does not collide with the pre-drawn line-art in Image (2)."
                    }));
                }
            }
        }
    }
    json!({
        "text_count": texts.len(),
        "shape_count": slide_spec["shapes"].as_array().map(Vec::len).unwrap_or(0),
        "artwork_count": slide_spec["artwork"].as_array().map(Vec::len).unwrap_or(0),
        "hard_issues": hard_issues,
        "warnings": []
    })
}

fn compact_source_texts(prep: &RestylePagePrep, include_box: bool) -> Vec<Value> {
    prep.source_texts
        .iter()
        .map(|st| {
            let mut m = Map::new();
            m.insert("shape_index".into(), st["shape_index"].clone());
            if include_box {
                m.insert("box_pt".into(), st["box_pt"].clone());
            }
            if let Some(sz) = st.get("size_pt").filter(|v| !v.is_null()) {
                m.insert("sz".into(), sz.clone());
            }
            if include_box && let Some(col) = st.get("color").and_then(Value::as_str) {
                m.insert("col".into(), json!(col));
            }
            if st.get("bold").and_then(Value::as_bool) == Some(true) {
                m.insert("b".into(), json!(true));
            }
            m.insert("text".into(), st["text"].clone());
            Value::Object(m)
        })
        .collect()
}

fn format_blank_clusters_section(
    prep: &RestylePagePrep,
    state: &RestylePageState,
) -> Option<String> {
    if prep.blank_clusters.is_empty() {
        return None;
    }
    let labels = if !prep.cluster_labels.is_empty() {
        &prep.cluster_labels
    } else {
        &state.planned_cluster_labels
    };
    let mut out = String::from(
        "\n[Blank-Plate Icon Clusters (NEVER cover with opaque fills, lines, or text)]\n",
    );
    if labels.is_empty() {
        out.push_str(&serde_json::to_string(&prep.blank_clusters).unwrap_or_default());
        out.push('\n');
    } else {
        for (idx, c) in prep.blank_clusters.iter().enumerate() {
            let lbl = labels
                .get(idx)
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("blank-plate illustration");
            out.push_str(&format!(
                "- [{:.1}, {:.1}, {:.1}, {:.1}]: {lbl}\n",
                c[0], c[1], c[2], c[3]
            ));
        }
    }
    Some(out)
}

fn effective_layout_notes<'a>(
    prep: &'a RestylePagePrep,
    state: &'a RestylePageState,
) -> Option<&'a str> {
    prep.layout_notes
        .as_deref()
        .or(state.planned_layout_notes.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn build_restyle_plan_prompt(
    prep: &RestylePagePrep,
    state: &RestylePageState,
    shared_brief: &str,
) -> (Vec<String>, String) {
    let [sw, sh] = prep.slide_size_pt;
    let mut attachments = vec![prep.ref_ruler.clone()];
    let mut legend = vec![if prep.has_external_reference {
        "(1) Stage-1 concept design with pt coordinate ruler"
    } else {
        "(1) original source slide with pt coordinate ruler"
    }];
    if let Some(bg) = &prep.bg_preview {
        attachments.push(bg.clone());
        legend.push("(2) clean blank line-art background plate");
    }
    let mut prompt = format!(
        "Task: Produce a semantic cluster map and concise `{sw} × {sh}` pt layout blueprint for slide {} (`{}`) of `{}` so a pure-text Rust author can build the slide cleanly without viewing images.\n\
        Images: {}.\n\
        Reply with ONLY one JSON object: {{\"cluster_labels\":[...],\"layout_notes\":\"...\"}}.\n",
        prep.slide_index,
        prep.page_id,
        prep.source_pptx,
        legend.join(", "),
    );
    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Restyle Brief]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }
    if !prep.blank_clusters.is_empty() {
        prompt.push_str(&format!(
            "\n[Blank-Plate Icon Clusters ({} boxes in exact order — label EVERY box)]\n",
            prep.blank_clusters.len()
        ));
        prompt.push_str(&serde_json::to_string(&prep.blank_clusters).unwrap_or_default());
        prompt.push('\n');
    }
    let compact = compact_source_texts(prep, !prep.has_external_reference);
    prompt.push_str("\n[Source Manuscript Text Shapes (source of truth for ALL numbers & copy)]\n");
    prompt.push_str(&serde_json::to_string(&compact).unwrap_or_default());
    prompt.push('\n');
    if let Some(err) = &state.last_error {
        prompt.push_str("\n[Previous Plan Output Error]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }
    (attachments, prompt)
}

fn build_restyle_judge_prompt(
    prep: &RestylePagePrep,
    state: &RestylePageState,
    shared_brief: &str,
    min_score: u8,
    blind_judge: bool,
) -> (Vec<String>, String) {
    let mut attachments = Vec::new();
    let mut legend = Vec::new();
    if blind_judge {
        let orig = if !prep.source_render_png.is_empty() {
            &prep.source_render_png
        } else {
            &prep.ref_ruler
        };
        attachments.push(orig.clone());
        legend.push("(1) ORIGINAL source slide (ground truth for all facts, numbers, dot counts, and arrow directions)");
        if let Some(bg) = &prep.bg_preview {
            attachments.push(bg.clone());
            legend.push("(2) clean blank line-art background plate");
        }
        if let Some(r) = &state.last_render_jpg {
            let idx = attachments.len() + 1;
            attachments.push(r.clone());
            legend.push(if idx == 3 {
                "(3) rendered pure-Rust PPTX slide with pt coordinate ruler"
            } else {
                "(2) rendered pure-Rust PPTX slide with pt coordinate ruler"
            });
        }
        if let Some(b) = &state.last_blank_jpg {
            let idx = attachments.len() + 1;
            attachments.push(b.clone());
            legend.push(if idx == 4 {
                "(4) text-stripped anti-cheat render (must show zero residual text)"
            } else {
                "(3) text-stripped anti-cheat render (must show zero residual text)"
            });
        }
    } else if let Some(cmp) = &state.last_compare_jpg {
        attachments.push(cmp.clone());
        legend.push("(1) side-by-side comparison [TARGET DESIGN | YOUR PURE-RUST RENDER]");
        attachments.push(prep.ref_ruler.clone());
        legend.push("(2) target design reference with exact pt coordinate ruler");
        if let Some(d) = &state.last_diff_jpg {
            attachments.push(d.clone());
            legend.push("(3) pixel-diff overlay highlighting mismatched regions in red");
        }
        if let Some(b) = &state.last_blank_jpg {
            attachments.push(b.clone());
            legend.push("(4) text-stripped anti-cheat render (must show zero residual text)");
        }
    } else {
        attachments.push(prep.ref_ruler.clone());
        legend.push(if prep.has_external_reference {
            "(1) target design reference with exact pt coordinate ruler"
        } else {
            "(1) original source slide with exact pt coordinate ruler"
        });
        if let Some(r) = &state.last_render_jpg {
            attachments.push(r.clone());
            legend.push("(2) rendered restyled DeckCraft PPTX slide with the same pt ruler");
        }
        if let Some(d) = &state.last_diff_jpg {
            attachments.push(d.clone());
            legend.push("(3) pixel-diff overlay highlighting mismatched regions in red");
        }
        if let Some(b) = &state.last_blank_jpg {
            attachments.push(b.clone());
            legend.push("(4) text-stripped anti-cheat render (must show zero residual text)");
        }
    }
    let [sw, sh] = prep.slide_size_pt;
    let mode_label = if blind_judge {
        "Blind Zero-Reference visual audit (scored strictly against the original source slide & manuscript)"
    } else {
        "Independent visual audit"
    };
    let mut prompt = format!(
        "Task: {mode_label} of restyled slide {} (`{}`, build round {}/{MAX_BUILD_ROUNDS}, pass threshold: score >= {min_score} and zero hard QA issues).\n\
        Images: {}.\n\
        Slide size: `{sw} × {sh}` pt.\n\
        Inspect the rendered pure-Rust PPTX carefully:\n\
        - Verify all bar lengths, progress ratios, dot counts, connectors, arrows, and dividers match the actual source numbers and visual hierarchy (never inverted bars, wrong dot counts, or misrouted arrows).\n\
        - Verify all text boxes are cleanly aligned, unclipped, legible (`Inter` + `Noto Sans SC`), and separated from background art, icons, bars, and borders.\n\
        - Verify icons/artwork are unclipped with clean transparent edges and zero duplicate ghost text, and verify the text-stripped render shows zero residual text.\n\
        Reply with ONLY one JSON object: {{\"pass\":true/false,\"score\":0..100,\"defects\":[\"[x,y,w,h] shape_index=N ...\"],\"harness_issue\":\"\"}} (omit `harness_issue` when none).\n",
        prep.slide_index,
        prep.page_id,
        state.turn,
        legend.join(", "),
    );
    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Restyle Brief]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }
    if let Some(clusters_sec) = format_blank_clusters_section(prep, state) {
        prompt.push_str(&clusters_sec);
    }
    let compact = compact_source_texts(prep, false);
    prompt.push_str("\n[Source Manuscript Text Shapes (truth for all verbatim copy & numbers)]\n");
    prompt.push_str(&serde_json::to_string(&compact).unwrap_or_default());
    prompt.push('\n');
    if !blind_judge && let Some(vdiff) = &state.last_visual_diff {
        prompt.push_str("\n[Objective Pixel Diff vs Target Reference]\n");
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

fn build_restyle_prompt(
    workspace: &Path,
    prep: &RestylePagePrep,
    state: &RestylePageState,
    phase: &str,
    shared_brief: &str,
    min_score: u8,
    author_text_only: bool,
) -> (Vec<String>, String) {
    let [sw, sh] = prep.slide_size_pt;
    let mut attachments = Vec::new();
    let legend = if author_text_only {
        "TEXT-ONLY AUTHOR MODE (no image attachments): follow the labeled `[Blank-Plate Icon Clusters]`, `[Layout Blueprint]`, and judge coordinate fixes directly.".to_string()
    } else if phase == "build" {
        attachments.push(prep.ref_ruler.clone());
        if let Some(bg) = &prep.bg_preview {
            attachments.push(bg.clone());
            "Images: (1) target/source slide with exact point-coordinate ruler, (2) replacement blank background.".to_string()
        } else {
            "Image: (1) target/source slide with exact point-coordinate ruler.".to_string()
        }
    } else {
        attachments.push(prep.ref_ruler.clone());
        let mut parts = vec!["(1) target/source slide with pt ruler"];
        if let Some(r) = &state.last_render_jpg {
            attachments.push(r.clone());
            parts.push("(2) your restyled DeckCraft render with the SAME pt ruler");
        }
        if let Some(d) = &state.last_diff_jpg {
            attachments.push(d.clone());
            parts.push("(3) pixel-diff overlay highlighting mismatched regions in red");
        }
        if let Some(b) = &state.last_blank_jpg {
            attachments.push(b.clone());
            parts.push("(4) text-hidden anti-cheat render");
        }
        format!("Images: {}.", parts.join(", "))
    };

    let mut prompt = if phase == "build" {
        let bg_guidance = if prep.background.is_some() {
            "BACKGROUND PLATE ATTACHED: Image (2) is ALREADY installed as the full-bleed slide background (paper grain + pre-drawn engineering line-art). Do NOT emit `canvas_color` and do NOT cover the pre-drawn illustrations or paper texture with opaque white cards. Add ONLY native vector data marks (bars, dots, connectors, hairlines, pills) and align text cleanly around the background art.\n"
        } else {
            "STANDALONE RESTYLE (NO EXTERNAL BACKGROUND): Prefer refined editorial restraint (subtle warm neutral `canvas_color`, `0.75pt` hairlines, whitespace separation rather than heavy boxed cards). To preserve intricate technical line-art/hardware icons from the source slide, add `artwork` items referencing the TEXT-FREE source plate `\"image\":\"{src}\"` with `\"crop_pt\":[x,y,w,h]` in the EXACT `960×540 pt` ruler coordinates (keep `\"vectorize\":false` so edge-background transparency + text erasure keep thin 1px line-art razor-sharp; use `\"vectorize\":true` ONLY for bold solid-filled flat logos).\n"
        }
        .replace("{src}", &prep.source_png);
        let layout_note = if prep.has_external_reference {
            "EXTERNAL TARGET LAYOUT: Image (1) is a NEW target design whose layout differs from the old source `.pptx`! Do NOT keep old source coordinates — reposition EVERY `shape_index` via `upsert_texts` to its EXACT new `[x, y, w, h]` coordinates read from Image (1)'s pt ruler so text NEVER collides with the pre-drawn line-art in Image (2).\n"
        } else {
            ""
        };
        format!(
            "Task: Restyle slide {} (`{}`) of `{}` on pure-Rust DeckCraft (round 1/{MAX_BUILD_ROUNDS}, target judge score >= {min_score}).\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points (`units=\"pt\"`). Every `box` is `[x, y, width, height]` in points.\n\
            {bg_guidance}\
            {layout_note}\
            PRE-LOADED SOURCE TEXTS: every `shape_index` listed below is ALREADY seeded with its original paragraphs/runs (and speaker notes are preserved verbatim). Use `latin_font:\"Inter\"` + `font:\"Noto Sans SC\"` for crisp Latin/CJK typography; send ONLY `upsert_texts` (optional `para_sizes_pt`/`para_colors`/`para_bolds` for multi-paragraph hero titles) to reposition/restyle them, plus native `shapes` and optional `artwork`.\n\
            Schema (ONE compact minified JSON object):\n\
            {{\n\
              \"canvas_color\":\"F2F0ED\",\n\
              \"upsert_texts\":[{{\"shape_index\":0,\"box\":[x,y,w,h],\"size_pt\":24,\"color\":\"352F2D\",\"emphasis_color\":\"86534A\",\"bold\":true,\"align\":\"left\",\"wrap\":true,\"latin_font\":\"Inter\",\"font\":\"Noto Sans SC\"}}],\n\
              \"shapes\":[{{\"id\":\"rule1\",\"preset\":\"rect\",\"box\":[24,62,912,0.75],\"color\":\"ACA198\",\"z\":-10}},{{\"id\":\"dots1\",\"preset\":\"ellipse\",\"box\":[420,210,9,9],\"color\":\"2D5A7B\",\"repeat\":{{\"cols\":5,\"dx\":14,\"filled\":4,\"empty_color\":\"none\",\"empty_border_color\":\"9E978E\"}}}}],\n\
              \"artwork\":[{{\"id\":\"icon1\",\"image\":\"{}\",\"box\":[x,y,w,h],\"crop_pt\":[x,y,w,h],\"vectorize\":false}}]\n\
            }}\n",
            prep.slide_index, prep.page_id, prep.source_pptx, prep.source_png
        )
    } else {
        let next_round = (state.turn + 1).min(MAX_BUILD_ROUNDS);
        format!(
            "Task: Repair restyled slide {} (`{}`) based on independent judge feedback and QA (round {next_round}/{MAX_BUILD_ROUNDS}, target judge score >= {min_score} and zero hard QA issues).\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points.\n\
            Fix every judge defect, pixel-diff hotspot, and hard QA issue in ONE compact delta patch (`upsert_texts`, `upsert_shapes`, `remove_shapes`, `upsert_artwork`, `remove_artwork`). Your repaired slide will be re-verified by the independent judge.\n",
            prep.slide_index, prep.page_id
        )
    };

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Restyle Brief]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }
    if let Some(clusters_sec) = format_blank_clusters_section(prep, state) {
        prompt.push_str(&clusters_sec);
    }
    if let Some(notes) = effective_layout_notes(prep, state) {
        prompt.push_str("\n[Layout Blueprint]\n");
        prompt.push_str(notes);
        prompt.push('\n');
    }

    if phase == "build" {
        let compact = compact_source_texts(prep, !prep.has_external_reference);
        prompt.push_str("\n[Source Manuscript Text Shapes (preserve EVERY shape_index)]\n");
        prompt.push_str(&serde_json::to_string(&compact).unwrap_or_default());
        prompt.push('\n');
    } else {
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
            prompt.push_str("\n[Deterministic QA]\n");
            prompt.push_str(&serde_json::to_string(qa).unwrap_or_default());
            prompt.push('\n');
        }
        if let Some(ap) = &state.last_author_path
            && let Ok(raw) = fs::read_to_string(workspace.join(ap))
        {
            prompt.push_str("\n[Current Slide Restyle JSON]\n");
            prompt.push_str(&raw);
            prompt.push('\n');
        }
    }

    if let Some(err) = &state.last_error {
        prompt.push_str("\n[Previous Error — fix completely]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }

    (attachments, prompt)
}

/// Assemble all restyled slides into one unified `.pptx` preserving all speaker notes
/// and exact source text runs.
pub fn finalize_restyle(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    source_pptx: &str,
    page_ids: &[String],
    deliverable: &str,
) -> Result<Value> {
    let mut slides = Vec::with_capacity(page_ids.len());
    let mut audit_rows = Vec::with_capacity(page_ids.len());
    let mut all_harness_issues = Vec::new();
    let mut approved_slides = 0usize;
    let mut unapproved_slides = Vec::new();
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
            .last_slide_spec_path
            .ok_or_else(|| eyre!("restyle slide `{pid}` has no built spec"))?;
        let s: Value = serde_json::from_slice(&fs::read(workspace.join(&spec_rel))?)?;
        slides.push(s);
    }

    let combined_rel = format!("{}/combined-restyle.json", root_dir_rel(short_id));
    fs::write(
        workspace.join(&combined_rel),
        serde_json::to_vec_pretty(&json!({
            "units": "pt",
            "strict_text_preservation": true,
            "slides": slides
        }))?,
    )?;

    let stem = Path::new(deliverable)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("deck");
    let (render_dir, blank_pptx, gallery_jpg) = match Path::new(deliverable).parent() {
        Some(p) if !p.as_os_str().is_empty() => (
            format!("{}/{stem}-rendered", p.to_string_lossy()),
            format!("{}/{stem}-blank.pptx", p.to_string_lossy()),
            format!("{}/{stem}-gallery.jpg", p.to_string_lossy()),
        ),
        _ => (
            format!("{stem}-rendered"),
            format!("{stem}-blank.pptx"),
            format!("{stem}-gallery.jpg"),
        ),
    };

    let res = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "restyle",
            "source": source_pptx,
            "spec": combined_rel,
            "output": deliverable,
            "blank_output": blank_pptx,
            "render_dir": render_dir,
            "width": PREVIEW_WIDTH
        }),
        Some(coordinator),
    )?;
    if res["tool_success"] == false {
        bail!("final DeckCraft restyle failed: {res}");
    }

    let slide_count = res["slide_count"].as_u64().unwrap_or(0) as usize;
    let gallery_rel = if slide_count > 0 {
        let mut rows = Vec::new();
        for chunk_start in (1..=slide_count).step_by(4) {
            let chunk_end = (chunk_start + 3).min(slide_count);
            let mut imgs = Vec::new();
            let mut labels = Vec::new();
            for s in chunk_start..=chunk_end {
                let rel = format!("{render_dir}/slide-{s:03}.png");
                if workspace.join(&rel).is_file() {
                    imgs.push(json!(rel));
                    labels.push(format!("P{s:02}"));
                }
            }
            if !imgs.is_empty() {
                rows.push(json!({ "label": labels.join(" | "), "images": imgs }));
            }
        }
        if !rows.is_empty() {
            let cs = pptx_bridge::run_pptx_tool(
                workspace,
                json!({
                    "action": "contact_sheet",
                    "output": gallery_jpg,
                    "cell_width": 640,
                    "quality": 90,
                    "rows": rows
                }),
                Some(coordinator),
            );
            cs.ok()
                .filter(|v| v["tool_success"] != false && workspace.join(&gallery_jpg).is_file())
                .map(|_| gallery_jpg)
        } else {
            None
        }
    } else {
        None
    };

    let inspect = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "inspect", "input": deliverable }),
        Some(coordinator),
    )
    .unwrap_or(Value::Null);

    let verification = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "verify_restyle",
            "source": source_pptx,
            "output": deliverable
        }),
        Some(coordinator),
    )
    .unwrap_or(Value::Null);

    Ok(json!({
        "status": if unapproved_slides.is_empty() { "assembled" } else { "assembled_with_unapproved_slides" },
        "workflow": "pptx_restyle",
        "deliverable": deliverable,
        "blank_deliverable": blank_pptx,
        "render_dir": render_dir,
        "gallery": gallery_rel,
        "slide_count": res["slide_count"],
        "restyled_slides": res["restyled_slides"],
        "approved_slides": approved_slides,
        "unapproved_slides": unapproved_slides,
        "preserved_text_boxes": res["preserved_text_boxes"],
        "preserved_notes_slides": res["preserved_notes_slides"],
        "native_shapes": res["native_shapes"],
        "vectorized_shapes": res["vectorized_shapes"],
        "vectorize_truncated_paths": res["vectorize_truncated_paths"],
        "verification": verification,
        "font_summary": inspect["font_summary"],
        "harness_issues": all_harness_issues,
        "pages": audit_rows
    }))
}

fn extract_rust_source(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("empty Rust code reply");
    }
    for fence in ["```rust", "```rs", "```"] {
        if let Some(start) = trimmed.find(fence) {
            let after = &trimmed[start + fence.len()..];
            let body = after
                .strip_prefix('\n')
                .or_else(|| after.strip_prefix("\r\n"))
                .unwrap_or(after);
            if let Some(end) = body.find("```") {
                let code = body[..end].trim();
                if !code.is_empty() {
                    return Ok(code.to_string());
                }
            }
        }
    }
    if trimmed.contains("fn main") {
        return Ok(trimmed.to_string());
    }
    bail!("reply did not contain a Rust `fn main()` program")
}

fn validate_restyle_rust_source(code: &str) -> Result<()> {
    if !code.contains("fn main") {
        bail!("Rust restyle source must define `fn main()`");
    }
    for forbidden in [
        "unsafe ",
        "unsafe{",
        "std::process",
        "process::Command",
        "std::net",
        "std::fs::remove",
        "include_bytes!",
        "include_str!",
    ] {
        if code.contains(forbidden) {
            bail!("disallowed Rust construct `{forbidden}` in restyle slide program");
        }
    }
    Ok(())
}

fn compile_and_run_restyle_code(
    workspace: &Path,
    prep: &RestylePagePrep,
    code_dir_rel: &str,
) -> Result<Value> {
    let code_dir = workspace.join(code_dir_rel);
    let sdk_src = prep
        .sdk_rel
        .as_deref()
        .map(|rel| workspace.join(rel))
        .filter(|p| p.is_file())
        .ok_or_else(|| eyre!("missing prepared restyle_sdk.rs"))?;
    fs::copy(&sdk_src, code_dir.join("restyle_sdk.rs"))
        .wrap_err("copy restyle_sdk.rs into code dir")?;

    let rustc = std::env::var("OCTOS_RUSTC_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "rustc".to_string());
    let bin_name = if cfg!(windows) {
        "build_slide.exe"
    } else {
        "build_slide"
    };
    let compile_out = Command::new(&rustc)
        .current_dir(&code_dir)
        .args(["--edition", "2024", "build_slide.rs", "-o", bin_name])
        .stdin(Stdio::null())
        .output()
        .wrap_err_with(|| format!("invoke `{rustc}` to compile build_slide.rs"))?;
    if !compile_out.status.success() {
        let stderr = String::from_utf8_lossy(&compile_out.stderr);
        bail!("rustc compile failed:\n{stderr}");
    }

    let mut child = Command::new(code_dir.join(bin_name))
        .current_dir(&code_dir)
        .env("OCTOS_RESTYLE_SPEC_ONLY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .wrap_err("spawn compiled build_slide")?;
    let deadline = Instant::now() + RUST_EXEC_TIMEOUT;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "build_slide timed out after {}s",
                RUST_EXEC_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let run_out = child.wait_with_output()?;
    if !run_out.status.success() {
        let stderr = String::from_utf8_lossy(&run_out.stderr);
        bail!("build_slide exited with error:\n{stderr}");
    }
    let spec_path = code_dir.join("slide_spec.json");
    let bytes = fs::read(&spec_path)
        .wrap_err("build_slide did not emit slide_spec.json; call emit_slide_spec(...) or build_and_audit(...)")?;
    serde_json::from_slice(&bytes).wrap_err("parse slide_spec.json emitted by build_slide")
}

fn merge_engine_audits_into_qa(qa: &mut Value, engine_audit: &Value) {
    let Some(obj) = qa.as_object_mut() else {
        return;
    };
    obj.insert("engine_audits".into(), engine_audit.clone());
    let Some(hard) = obj.get_mut("hard_issues").and_then(Value::as_array_mut) else {
        return;
    };
    if let Some(overlaps) = engine_audit.get("text_overlaps").and_then(Value::as_array) {
        for item in overlaps {
            hard.push(json!({
                "code": "TEXT_OVERLAP_ENGINE",
                "detail": item,
                "fix": "Separate the overlapping text boxes so they have clean margin clearance."
            }));
        }
    }
    if let Some(covers) = engine_audit
        .get("opaque_artwork_covers")
        .and_then(Value::as_array)
    {
        for item in covers {
            hard.push(json!({
                "code": "OPAQUE_ARTWORK_COVER",
                "detail": item,
                "fix": "Remove opaque fill (`fill(\"none\")`) or reposition shape so the pre-drawn blank-plate icon stays 100% visible."
            }));
        }
    }
    if let Some(overflows) = engine_audit.get("text_overflow").and_then(Value::as_array) {
        for item in overflows {
            hard.push(json!({
                "code": "TEXT_OVERFLOW",
                "detail": item,
                "fix": "Widen/heighten the text box or reduce font size slightly so text fits cleanly without overflow or 1-2 char vertical wrapping."
            }));
        }
    }
    if let Some(hits) = engine_audit
        .get("shape_hits_text")
        .and_then(Value::as_array)
    {
        for item in hits {
            hard.push(json!({
                "code": "STROKE_HITS_TEXT",
                "detail": item,
                "fix": "Shorten or offset the connector/arc/rule so it stops outside the text box interior."
            }));
        }
    }
    if let Some(oob) = engine_audit.get("out_of_bounds").and_then(Value::as_array) {
        for item in oob {
            hard.push(json!({
                "code": "OUT_OF_BOUNDS",
                "detail": item,
                "fix": "Keep every text box and shape strictly inside the slide canvas bounds."
            }));
        }
    }
    if let Some(ink_hits) = engine_audit
        .get("blank_ink_collisions")
        .and_then(Value::as_array)
    {
        for item in ink_hits {
            hard.push(json!({
                "code": "BLANK_INK_COLLISION",
                "detail": item,
                "fix": "Move the colliding text box or shape clear of the pre-drawn blank-plate illustration cluster."
            }));
        }
    }
}

fn build_restyle_code_prompt(
    workspace: &Path,
    prep: &RestylePagePrep,
    state: &RestylePageState,
    phase: &str,
    shared_brief: &str,
    min_score: u8,
    author_text_only: bool,
) -> (Vec<String>, String) {
    let [sw, sh] = prep.slide_size_pt;
    let mut attachments = Vec::new();
    let legend = if author_text_only {
        "TEXT-ONLY AUTHOR MODE (no image attachments): follow `[Blank-Plate Icon Clusters]`, `[Layout Blueprint]`, and judge coordinate fixes directly.".to_string()
    } else if phase == "build" {
        attachments.push(prep.ref_ruler.clone());
        if let Some(bg) = &prep.bg_preview {
            attachments.push(bg.clone());
            "Images: (1) target/source slide with exact point-coordinate ruler, (2) replacement blank background.".to_string()
        } else {
            "Image: (1) target/source slide with exact point-coordinate ruler.".to_string()
        }
    } else {
        let mut parts = Vec::new();
        if let Some(cmp) = &state.last_compare_jpg {
            attachments.push(cmp.clone());
            parts.push("(1) side-by-side comparison [TARGET DESIGN | YOUR PURE-RUST RENDER]");
            attachments.push(prep.ref_ruler.clone());
            parts.push("(2) target design with pt ruler");
        } else {
            attachments.push(prep.ref_ruler.clone());
            parts.push("(1) target/source slide with pt ruler");
            if let Some(r) = &state.last_render_jpg {
                attachments.push(r.clone());
                parts.push("(2) your restyled DeckCraft render with pt ruler");
            }
        }
        if let Some(b) = &state.last_blank_jpg {
            attachments.push(b.clone());
            parts.push("(3) text-hidden anti-cheat render");
        }
        format!("Images: {}.", parts.join(", "))
    };

    let bg_arg = prep.background.as_deref().unwrap_or("#F5F2EE");
    let mut prompt = if phase == "build" {
        format!(
            "Task: Write ONE complete Edition 2024 Rust program (`include!(\"restyle_sdk.rs\"); fn main() {{ ... }}`) to restyle slide {} (`{}`) of `{}` on pure-Rust DeckCraft (round 1/{MAX_BUILD_ROUNDS}, target judge score >= {min_score}).\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points. Pass `{bg_arg:?}` as the second argument to `emit_slide_spec({}, {bg_arg:?}, &shapes, &texts);`.\n\
            {RESTYLE_CODE_SDK_SUMMARY}\n",
            prep.slide_index, prep.page_id, prep.source_pptx, prep.slide_index
        )
    } else {
        let next_round = (state.turn + 1).min(MAX_BUILD_ROUNDS);
        format!(
            "Task: Repair your Edition 2024 Rust program for slide {} (`{}`) based on independent judge feedback and pure-Rust audits (round {next_round}/{MAX_BUILD_ROUNDS}, target judge score >= {min_score} and zero hard issues).\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points. Output the COMPLETE updated `build_slide.rs` program (calling `emit_slide_spec({}, {bg_arg:?}, &shapes, &texts);`).\n\
            {RESTYLE_CODE_SDK_SUMMARY}\n",
            prep.slide_index, prep.page_id, prep.slide_index
        )
    };

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Restyle Brief]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }
    if let Some(clusters_sec) = format_blank_clusters_section(prep, state) {
        prompt.push_str(&clusters_sec);
    }
    if let Some(notes) = effective_layout_notes(prep, state) {
        prompt.push_str("\n[Layout Blueprint]\n");
        prompt.push_str(notes);
        prompt.push('\n');
    }

    let compact = compact_source_texts(prep, !prep.has_external_reference);
    prompt.push_str("\n[Source Manuscript Text Shapes (preserve EVERY shape_index)]\n");
    prompt.push_str(&serde_json::to_string(&compact).unwrap_or_default());
    prompt.push('\n');

    if phase != "build" || state.last_code_path.is_some() {
        if let Some(judge) = &state.last_judge {
            prompt.push_str("\n[Independent Judge Verdict — address every defect]\n");
            prompt.push_str(&serde_json::to_string(judge).unwrap_or_default());
            prompt.push('\n');
        }
        if let Some(vdiff) = &state.last_visual_diff {
            prompt.push_str("\n[Objective Visual Diff vs Target Reference]\n");
            prompt.push_str(&serde_json::to_string(vdiff).unwrap_or_default());
            prompt.push('\n');
        }
        if let Some(qa) = &state.last_qa {
            prompt.push_str("\n[Pure-Rust Geometry & Audit Report]\n");
            prompt.push_str(&serde_json::to_string(qa).unwrap_or_default());
            prompt.push('\n');
        }
        if let Some(cp) = &state.last_code_path
            && let Ok(code) = fs::read_to_string(workspace.join(cp))
        {
            prompt.push_str("\n[Current build_slide.rs]\n```rust\n");
            prompt.push_str(&code);
            prompt.push_str("\n```\n");
        }
    }
    if let Some(err) = &state.last_error {
        prompt.push_str("\n[Previous Compile / Runtime Error — fix completely]\n");
        prompt.push_str(err);
        prompt.push('\n');
    }
    (attachments, prompt)
}

fn estimate_text_pt_width(text: &str, size_pt: f64) -> f64 {
    let em: f64 = text
        .chars()
        .map(|ch| {
            if ch.is_ascii() {
                if ch.is_ascii_whitespace() { 0.30 } else { 0.56 }
            } else {
                1.0
            }
        })
        .sum();
    em * size_pt.max(6.0)
}

/// Expand a model-supplied `crop_pt` box to include the full connected ink contour of the
/// engineering illustration/icon in `src_rgb`, while stopping strictly at external source
/// text boxes so neighboring labels are never pulled into the crop.
fn snap_crop_pt_to_ink(
    src_rgb: &image::RgbImage,
    sw: f64,
    sh: f64,
    initial_pt: [f64; 4],
    text_boxes_pt: &[[f64; 4]],
) -> [f64; 4] {
    let (iw, ih) = src_rgb.dimensions();
    if iw < 32 || ih < 32 || sw <= 0.0 || sh <= 0.0 {
        return initial_pt;
    }
    let sx = f64::from(iw) / sw;
    let sy = f64::from(ih) / sh;

    let ix0 = ((initial_pt[0] * sx).floor().max(0.0) as u32).min(iw - 1);
    let iy0 = ((initial_pt[1] * sy).floor().max(0.0) as u32).min(ih - 1);
    let ix1 = (((initial_pt[0] + initial_pt[2]) * sx).ceil().max(1.0) as u32).min(iw);
    let iy1 = (((initial_pt[1] + initial_pt[3]) * sy).ceil().max(1.0) as u32).min(ih);
    if ix1 <= ix0 + 2 || iy1 <= iy0 + 2 {
        return initial_pt;
    }

    // Estimate canvas background color from 4 slide corners.
    let corners = [
        src_rgb.get_pixel(4, 4).0,
        src_rgb.get_pixel(iw - 5, 4).0,
        src_rgb.get_pixel(4, ih - 5).0,
        src_rgb.get_pixel(iw - 5, ih - 5).0,
    ];
    let bg_r = corners.iter().map(|c| i32::from(c[0])).sum::<i32>() / 4;
    let bg_g = corners.iter().map(|c| i32::from(c[1])).sum::<i32>() / 4;
    let bg_b = corners.iter().map(|c| i32::from(c[2])).sum::<i32>() / 4;

    let max_ex = ((f64::from(ix1 - ix0) * 0.45).clamp(48.0, 180.0)).round() as u32;
    let max_ey = ((f64::from(iy1 - iy0) * 0.45).clamp(48.0, 160.0)).round() as u32;
    let roi_x0 = ix0.saturating_sub(max_ex);
    let roi_y0 = iy0.saturating_sub(max_ey);
    let roi_x1 = (ix1 + max_ex).min(iw);
    let roi_y1 = (iy1 + max_ey).min(ih);
    let rw = (roi_x1 - roi_x0) as usize;
    let rh = (roi_y1 - roi_y0) as usize;
    if rw < 4 || rh < 4 {
        return initial_pt;
    }

    // Mark external source text boxes as hard BFS barriers (keep initial seed clear).
    let mut barrier = vec![false; rw * rh];
    for tb in text_boxes_pt {
        let tx0 = ((tb[0] * sx).floor().max(0.0) as u32).saturating_sub(2);
        let ty0 = ((tb[1] * sy).floor().max(0.0) as u32).saturating_sub(2);
        let tx1 = (((tb[0] + tb[2]) * sx).ceil().max(1.0) as u32 + 2).min(iw);
        let ty1 = (((tb[1] + tb[3]) * sy).ceil().max(1.0) as u32 + 2).min(ih);
        let bx0 = tx0.max(roi_x0);
        let by0 = ty0.max(roi_y0);
        let bx1 = tx1.min(roi_x1);
        let by1 = ty1.min(roi_y1);
        for y in by0..by1 {
            let row = (y - roi_y0) as usize * rw;
            for x in bx0..bx1 {
                if x >= ix0 && x < ix1 && y >= iy0 && y < iy1 {
                    continue;
                }
                barrier[row + (x - roi_x0) as usize] = true;
            }
        }
    }

    let is_ink = |x: u32, y: u32| -> bool {
        let p = src_rgb.get_pixel(x, y).0;
        let dist = (i32::from(p[0]) - bg_r).abs()
            + (i32::from(p[1]) - bg_g).abs()
            + (i32::from(p[2]) - bg_b).abs();
        dist > 55
    };

    let mut visited = vec![false; rw * rh];
    let mut queue = std::collections::VecDeque::new();
    for y in iy0..iy1 {
        let row = (y - roi_y0) as usize * rw;
        for x in ix0..ix1 {
            if is_ink(x, y) {
                let idx = row + (x - roi_x0) as usize;
                visited[idx] = true;
                queue.push_back((x, y));
            }
        }
    }
    if queue.is_empty() {
        return initial_pt;
    }

    // BFS with small 4px hop radius to bridge fine line-art gaps (CPU pins, icon outlines)
    // while strictly honoring external text barriers.
    let mut min_x = iw;
    let mut min_y = ih;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    while let Some((x, y)) = queue.pop_front() {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
        let nx0 = x.saturating_sub(4).max(roi_x0);
        let ny0 = y.saturating_sub(4).max(roi_y0);
        let nx1 = (x + 4).min(roi_x1 - 1);
        let ny1 = (y + 4).min(roi_y1 - 1);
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
        return initial_pt;
    }

    let pad_px = 4u32;
    let ox0 = min_x.saturating_sub(pad_px);
    let oy0 = min_y.saturating_sub(pad_px);
    let ox1 = (max_x + 1 + pad_px).min(iw);
    let oy1 = (max_y + 1 + pad_px).min(ih);
    let out_pt = [
        (f64::from(ox0) / sx * 10.0).round() / 10.0,
        (f64::from(oy0) / sy * 10.0).round() / 10.0,
        (f64::from(ox1 - ox0) / sx * 10.0).round() / 10.0,
        (f64::from(oy1 - oy0) / sy * 10.0).round() / 10.0,
    ];
    // Guard against runaway expansion covering most of the slide.
    if out_pt[2] * out_pt[3] > sw * sh * 0.62 {
        return initial_pt;
    }
    out_pt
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

    fn sample_prep() -> RestylePagePrep {
        RestylePagePrep {
            page_id: "S07".into(),
            slide_index: 7,
            source_pptx: "inputs/deck.pptx".into(),
            slide_size_pt: [960.0, 540.0],
            source_png: ".octos/restyle/x/source-blank-rendered/slide-007.png".into(),
            source_render_png: ".octos/restyle/x/source-rendered/slide-007.png".into(),
            ref_path: ".octos/restyle/x/source-rendered/slide-007.png".into(),
            has_external_reference: false,
            ref_ruler: ".octos/restyle/x/S07/ref-ruler.jpg".into(),
            background: None,
            bg_preview: None,
            blank_clusters: vec![],
            cluster_labels: vec![],
            layout_notes: None,
            sdk_rel: None,
            has_notes: true,
            source_texts: vec![
                json!({"shape_index": 0, "box_pt": [20.0, 20.0, 400.0, 32.0], "text": "Title"}),
                json!({"shape_index": 3, "box_pt": [40.0, 200.0, 300.0, 28.0], "text": "Body"}),
            ],
        }
    }

    #[test]
    fn normalize_slide_spec_maps_radius_strips_unknown_fields_and_preserves_missing_texts() {
        let prep = sample_prep();
        let author = json!({
            "canvas_color": "#f8f6f1",
            "shapes": [
                {
                    "id": "card1",
                    "preset": "roundRect",
                    "box": [14, 104, 520, 364],
                    "color": "#ffffff",
                    "border_color": "#d4c9b8",
                    "border_pt": 1,
                    "radius": 6,
                    "opacity": 0.9,
                    "label": "ignored"
                }
            ],
            "texts": [
                {
                    "shape_index": 0,
                    "box": [24, 18, 500, 34],
                    "color": "#14153a",
                    "size_pt": 22,
                    "extra_garbage": true
                }
            ]
        });
        let spec = normalize_slide_spec(Path::new("."), &prep, &author);
        assert_eq!(spec["canvas_color"], "F8F6F1");
        let sh = &spec["shapes"][0];
        assert_eq!(sh["corner_radius_pt"], 6.0);
        assert!(sh.get("radius").is_none());
        assert!(sh.get("opacity").is_none());
        assert!(sh.get("label").is_none());
        let texts = spec["texts"].as_array().expect("texts array");
        assert_eq!(
            texts.len(),
            2,
            "missing source text shape_index=3 auto-preserved"
        );
        assert_eq!(texts[0]["shape_index"], 0);
        assert!(texts[0].get("extra_garbage").is_none());
        assert_eq!(texts[1]["shape_index"], 3);
        assert_eq!(texts[1]["latin_font"], "Inter");
        assert_eq!(texts[1]["font"], "Noto Sans SC");
    }

    #[test]
    fn restyle_qa_flags_border_cutting_across_text() {
        let prep = sample_prep();
        let spec = json!({
            "slide_index": 7,
            "shapes": [
                {
                    "id": "apiBorder",
                    "preset": "rect",
                    "box": [150.0, 120.0, 100.0, 200.0],
                    "color": "none",
                    "border_color": "14153A",
                    "border_pt": 2.0
                }
            ],
            "texts": [
                {"shape_index": 0, "box": [20.0, 20.0, 400.0, 32.0]},
                {"shape_index": 3, "box": [40.0, 200.0, 300.0, 28.0]}
            ]
        });
        let qa = run_restyle_qa(Path::new("."), &prep, &spec, false);
        let issues = qa["hard_issues"].as_array().expect("hard_issues");
        assert!(
            issues
                .iter()
                .any(|i| i["code"] == "SHAPE_EDGE_CUTS_TEXT" && i["shape_id"] == "apiBorder")
        );
    }

    #[test]
    fn normalize_forces_wrap_true_for_long_multiline_paragraphs() {
        let mut prep = sample_prep();
        prep.source_texts[1] = json!({
            "shape_index": 3,
            "box_pt": [40.0, 200.0, 150.0, 48.0],
            "size_pt": 10.0,
            "text": "以 40-70× 补贴深度绑定开发者日常研发流，让工程师成为企业内部推手"
        });
        let author = json!({
            "texts": [
                {"shape_index": 0, "box": [20, 20, 400, 32], "wrap": false},
                {"shape_index": 3, "box": [40, 200, 150, 48], "size_pt": 10.0, "wrap": false}
            ]
        });
        let spec = normalize_slide_spec(Path::new("."), &prep, &author);
        let texts = spec["texts"].as_array().expect("texts");
        assert_eq!(texts[0]["wrap"], false, "short title stays unwrapped");
        assert_eq!(
            texts[1]["wrap"], true,
            "long multi-line paragraph auto-wrapped to prevent horizontal overflow"
        );
    }

    #[test]
    fn snap_crop_pt_to_ink_expands_clipped_icon_and_stops_at_text_barrier() {
        let mut img = image::RgbImage::from_pixel(960, 540, image::Rgb([242, 240, 237]));
        // Draw an icon outline spanning x=100..160, y=200..260.
        for y in 200..260 {
            for x in 100..160 {
                if x == 100 || x == 159 || y == 200 || y == 259 {
                    img.put_pixel(x, y, image::Rgb([53, 47, 45]));
                }
            }
        }
        // Draw nearby label text ink at x=100..160, y=275..290 (marked as text barrier).
        for y in 275..290 {
            for x in 100..160 {
                img.put_pixel(x, y, image::Rgb([53, 47, 45]));
            }
        }
        // Author clipped the top of the icon (started at y=220 instead of 200).
        let snapped = snap_crop_pt_to_ink(
            &img,
            960.0,
            540.0,
            [100.0, 220.0, 60.0, 42.0],
            &[[98.0, 274.0, 64.0, 18.0]],
        );
        assert!(
            snapped[1] <= 200.0,
            "expanded up to capture full icon top: {snapped:?}"
        );
        assert!(
            snapped[1] + snapped[3] < 274.0,
            "stopped cleanly before external text barrier: {snapped:?}"
        );
    }

    #[test]
    fn restyle_uses_shared_shape_normalizer_auto_excludes_text_and_handles_inline_remove() {
        let prep = sample_prep();
        let merged = merge_restyle_author(
            json!({
                "shapes": [
                    {"id": "old_box", "preset": "rect", "box": [10, 10, 50, 50], "color": "FFFFFF"},
                    {"id": "keep", "preset": "rect", "box": [10, 10, 50, 1], "color": "ACA198"}
                ]
            }),
            json!({
                "upsert_shapes": [
                    {"id": "old_box", "remove": true},
                    {"id": "up_line", "preset": "line", "box": [100, 300, 200, -120], "color": "345A60", "border_pt": 2.0}
                ]
            }),
        );
        let mut author = merged;
        author["artwork"] = json!([{
            "id": "icon1",
            "image": prep.source_png,
            "box": [16, 16, 120, 80],
            "crop_pt": [16, 16, 120, 80],
            "vectorize": false
        }]);
        author["texts"] = json!([{
            "shape_index": 0,
            "box": [20, 20, 400, 32],
            "para_sizes_pt": [42.0, 76.0],
            "para_colors": ["#352f2d", "#86534a"],
            "para_bolds": [true, true]
        }]);
        let spec = normalize_slide_spec(Path::new("."), &prep, &author);
        let shapes = spec["shapes"].as_array().unwrap();
        assert!(
            !shapes.iter().any(|s| s["id"] == "old_box"),
            "inline remove:true must drop old_box: {shapes:?}"
        );
        let up = shapes.iter().find(|s| s["id"] == "up_line").unwrap();
        assert_eq!(up["box"], json!([100.0, 180.0, 200.0, 120.0]));
        assert_eq!(up["color"], "none");
        assert_eq!(up["border_color"], "345A60");
        assert_eq!(up["path"], "M 0.0 120.0 L 200.0 0.0");

        let art = &spec["artwork"][0];
        let ex = art["exclude_pt"].as_array().unwrap();
        assert_eq!(
            ex.len(),
            1,
            "overlapping source text box [20,20,400,32] auto-added to exclude_pt"
        );
        let t0 = &spec["texts"][0];
        assert_eq!(t0["para_sizes_pt"], json!([42.0, 76.0]));
        assert_eq!(t0["para_colors"], json!(["352F2D", "86534A"]));
        assert_eq!(t0["para_bolds"], json!([true, true]));
    }

    #[test]
    fn extract_rust_source_validates_safety_and_merges_engine_audits() {
        let fenced =
            "Here is the slide:\n```rust\ninclude!(\"restyle_sdk.rs\");\nfn main() {}\n```\n";
        let code = extract_rust_source(fenced).unwrap();
        assert!(code.starts_with("include!(\"restyle_sdk.rs\");"));
        validate_restyle_rust_source(&code).unwrap();
        assert!(validate_restyle_rust_source("fn main() { unsafe {} }").is_err());
        assert!(
            validate_restyle_rust_source("fn main() { std::process::Command::new(\"sh\"); }")
                .is_err()
        );

        let mut qa = json!({ "hard_issues": [], "warnings": [] });
        merge_engine_audits_into_qa(
            &mut qa,
            &json!({
                "text_overlaps": [[1, 2, 0.42]],
                "opaque_artwork_covers": [["panel1", 0.08, [10.0, 20.0, 200.0, 150.0]]],
                "text_overflow": [{"shape_index": 71, "kind": "overflow_h"}],
                "shape_hits_text": [["arrow1", 12, 18.0]],
                "out_of_bounds": [["box1", [940.0, 10.0, 40.0, 20.0]]],
                "blank_ink_collisions": [[3, 0.09, [100.0, 100.0, 80.0, 24.0]]]
            }),
        );
        let issues = qa["hard_issues"].as_array().unwrap();
        assert_eq!(issues.len(), 6);
        let codes: Vec<&str> = issues.iter().filter_map(|i| i["code"].as_str()).collect();
        assert_eq!(
            codes,
            vec![
                "TEXT_OVERLAP_ENGINE",
                "OPAQUE_ARTWORK_COVER",
                "TEXT_OVERFLOW",
                "STROKE_HITS_TEXT",
                "OUT_OF_BOUNDS",
                "BLANK_INK_COLLISION",
            ]
        );
    }

    #[test]
    fn text_only_code_prompt_formats_labeled_clusters_and_blind_judge_omits_stage1_ref() {
        let mut prep = sample_prep();
        prep.has_external_reference = true;
        prep.ref_path = "inputs/design-07.jpg".into();
        prep.background = Some("inputs/blank-07.jpg".into());
        prep.bg_preview = Some(".octos/restyle/x/S07/bg-1376.jpg".into());
        prep.blank_clusters = vec![[131.4, 205.7, 31.4, 34.3], [237.1, 257.1, 28.6, 34.3]];
        prep.cluster_labels = vec!["Mic icon".into(), "Branch icon".into()];
        prep.layout_notes = Some("Left scatter plot x=24..470; right booktabs table.".into());

        let state = RestylePageState {
            turn: 1,
            last_render_jpg: Some(".octos/restyle/x/S07/render-a0.jpg".into()),
            last_compare_jpg: Some(".octos/restyle/x/S07/compare-a0.jpg".into()),
            last_diff_jpg: Some(".octos/restyle/x/S07/diff-a0.jpg".into()),
            last_blank_jpg: Some(".octos/restyle/x/S07/blank-a0.jpg".into()),
            last_visual_diff: Some(json!({"mismatch_pct": 4.2})),
            ..RestylePageState::default()
        };

        let (author_atts, author_prompt) = build_restyle_code_prompt(
            Path::new("."),
            &prep,
            &state,
            "build",
            "KDN borderless theme",
            90,
            true,
        );
        assert!(author_atts.is_empty());
        assert!(author_prompt.contains("- [131.4, 205.7, 31.4, 34.3]: Mic icon"));
        assert!(author_prompt.contains("- [237.1, 257.1, 28.6, 34.3]: Branch icon"));
        assert!(author_prompt.contains("Left scatter plot x=24..470"));

        let (judge_atts, judge_prompt) =
            build_restyle_judge_prompt(&prep, &state, "KDN borderless theme", 90, true);
        assert_eq!(
            judge_atts,
            vec![
                ".octos/restyle/x/source-rendered/slide-007.png",
                ".octos/restyle/x/S07/bg-1376.jpg",
                ".octos/restyle/x/S07/render-a0.jpg",
                ".octos/restyle/x/S07/blank-a0.jpg",
            ]
        );
        assert!(!judge_prompt.contains("Objective Pixel Diff vs Target Reference"));
        assert!(judge_prompt.contains("Source Manuscript Text Shapes"));
        assert!(judge_prompt.contains("Mic icon"));
    }
}
