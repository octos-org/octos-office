//! Codex-style single-owner DeckCraft + VectorCraft restyle workflow (`workflow = "pptx_restyle"`).
//!
//! Opens an existing `.pptx`, extracts its exact source text shapes & speaker notes
//! via pure-Rust DeckCraft (`extract_manuscript`), lets one page author restyle each
//! slide in parallel (with a bold 2× point-coordinate ruler, native DrawingML shapes,
//! and optional `vectorcraft-trace` vectorization), and assembles the final `.pptx`
//! preserving 100% of source paragraphs/runs and speaker notes with zero PowerPoint
//! or LibreOffice dependency.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use eyre::{Context as _, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{pptx_bridge, pptx_direct};

const PREVIEW_WIDTH: u32 = 1376;
const MAX_TURNS: u32 = 3;
const MAX_ATTEMPTS: u32 = 5;
const MAX_ERROR_CHARS: usize = 2000;

const RESTYLE_SYSTEM_PROMPT: &str = "\
You are an expert presentation engineer restyling an existing PowerPoint deck directly on the pure-Rust DeckCraft + VectorCraft engine.\n\
Keep internal reasoning short and decisive (under 300 words — round coordinates to the nearest 2pt) and output ONLY one valid JSON object with no markdown fences.\n\
Every non-empty source text shape (`shape_index`) MUST be preserved verbatim — you control ONLY its layout (`box`), typography (`size_pt`, `color`, `emphasis_color`, `bold`, `italic`, `align`, `wrap`, `rotation`, `font`, `line_spacing`), background/canvas color, native DrawingML `shapes` (cards, bars, dividers, custom Bezier `path`, arrows), and optional `artwork` (with optional `vectorize: true` to trace flat diagrams/icons into native OOXML vector paths!). Speaker notes are preserved automatically.";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RestylePageInput {
    pub slide_index: usize,
    #[serde(default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub background: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RestylePagePrep {
    pub page_id: String,
    pub slide_index: usize,
    pub source_pptx: String,
    pub slide_size_pt: [f64; 2],
    pub ref_ruler: String,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub bg_preview: Option<String>,
    pub has_notes: bool,
    pub source_texts: Vec<Value>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct RestylePageState {
    pub turn: u32,
    pub attempts: u32,
    pub done: bool,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_author_path: Option<String>,
    #[serde(default)]
    pub last_slide_spec_path: Option<String>,
    #[serde(default)]
    pub last_render_jpg: Option<String>,
    #[serde(default)]
    pub last_blank_jpg: Option<String>,
    #[serde(default)]
    pub last_qa: Option<Value>,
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
/// point-coordinate ruler overlays in parallel. Returns the ordered list of page IDs (`S01`, ...).
pub fn prepare_restyle(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    source_pptx: &str,
    pages_override: &[RestylePageInput],
) -> Result<Vec<String>> {
    let base_rel = root_dir_rel(short_id);
    fs::create_dir_all(workspace.join(&base_rel))?;

    let manuscript_rel = format!("{base_rel}/manuscript.json");
    let source_render_rel = format!("{base_rel}/source-rendered");
    let extracted = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "extract_manuscript",
            "input": source_pptx,
            "output": manuscript_rel,
            "render_dir": source_render_rel,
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
                background: None,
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

        let ref_img_rel = t
            .reference
            .clone()
            .unwrap_or_else(|| format!("{source_render_rel}/slide-{:03}.png", t.slide_index));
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

        let bg_preview = if let Some(bg) = &t.background {
            let bg_img = image::open(workspace.join(bg))
                .wrap_err_with(|| format!("open restyle background `{bg}`"))?;
            let prev_rel = format!("{dir_rel}/bg-1376.jpg");
            pptx_direct::save_jpeg_preview(&bg_img, &workspace.join(&prev_rel), PREVIEW_WIDTH)?;
            Some(prev_rel)
        } else {
            None
        };

        let sinfo = &slides_arr[t.slide_index - 1];
        let source_texts = sinfo["texts"].as_array().cloned().unwrap_or_default();
        let has_notes = sinfo["has_notes"].as_bool().unwrap_or(false);

        let prep = RestylePagePrep {
            page_id: pid.clone(),
            slide_index: t.slide_index,
            source_pptx: source_pptx.to_string(),
            slide_size_pt: [sw, sh],
            ref_ruler: ref_ruler_rel,
            background: t.background.clone(),
            bg_preview,
            has_notes,
            source_texts,
        };
        fs::write(
            prep_path(workspace, short_id, &pid),
            serde_json::to_vec_pretty(&prep)?,
        )?;
        save_state(workspace, short_id, &pid, &RestylePageState::default())?;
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
    shared_brief: &str,
    effort: &str,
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
                            state,
                            reply_rel,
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
        summaries.push(json!({
            "id": pid,
            "done": state.done,
            "turn": state.turn,
            "attempts": state.attempts,
            "hard_issues": hard_issues,
            "last_error": state.last_error
        }));
        if state.done {
            continue;
        }
        all_done = false;
        let prep = load_prep(workspace, short_id, pid)?;
        let phase = match state.turn {
            0 => "build",
            1 => "polish",
            _ => "final_polish",
        };
        let (attachments, prompt) =
            build_restyle_prompt(workspace, &prep, &state, phase, shared_brief);
        jobs.push(json!({
            "item": pid,
            "phase": phase,
            "role": "author",
            "identity": format!("session:restyle-{short_id}-{pid}"),
            "serial_group": Value::Null,
            "system_instructions": RESTYLE_SYSTEM_PROMPT,
            "attachments": attachments,
            "prompt": prompt,
            "allowed_tools": [],
            "max_model_calls": 1,
            "fresh_session": true,
            "effort": effort,
            "max_output_tokens": 12288u32,
            "output_path": expected_reply_path(short_id, pid, state.attempts),
            "state_key": format!("restyle:{pid}:{phase}:a{}", state.attempts)
        }));
    }

    Ok(json!({
        "done": all_done,
        "blocked": !all_done && jobs.is_empty(),
        "jobs": jobs,
        "summary": {
            "workflow": "pptx_restyle",
            "pages": summaries
        }
    }))
}

fn seed_restyle_author(prep: &RestylePagePrep) -> Value {
    let texts: Vec<Value> = prep
        .source_texts
        .iter()
        .map(|st| {
            json!({
                "shape_index": st["shape_index"],
                "box": st["box_pt"],
                "wrap": true,
                "font": "Noto Sans SC"
            })
        })
        .collect();
    let mut obj = json!({
        "slide_index": prep.slide_index,
        "canvas_color": "F8F6F1",
        "texts": texts,
        "shapes": [],
        "artwork": []
    });
    if let Some(bg) = &prep.background {
        obj["background"] = json!(bg);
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
    if let Some(c) = pobj.get("canvas_color").and_then(Value::as_str) {
        base.insert("canvas_color".into(), json!(c));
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
                    if let Some(id) = iobj.get("id").and_then(Value::as_str)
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

fn process_restyle_reply(
    workspace: &Path,
    short_id: &str,
    coordinator: &str,
    page_id: &str,
    mut state: RestylePageState,
    reply_rel: String,
) -> Result<()> {
    let raw = fs::read_to_string(workspace.join(&reply_rel))
        .wrap_err_with(|| format!("read `{reply_rel}`"))?;
    let attempt = state.attempts;
    state.attempts += 1;
    state.consumed_outputs.push(reply_rel);

    let prep = load_prep(workspace, short_id, page_id)?;
    let parsed = match pptx_direct::extract_json_object(&raw) {
        Ok(v) => v,
        Err(err) => {
            state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
            if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                state.done = true;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
    };

    let explicit_done = parsed.get("done").and_then(Value::as_bool) == Some(true);
    let has_patch = [
        "texts",
        "upsert_texts",
        "shapes",
        "upsert_shapes",
        "remove_shapes",
        "artwork",
        "upsert_artwork",
        "remove_artwork",
        "canvas_color",
        "background",
    ]
    .iter()
    .any(|k| parsed.get(*k).is_some());

    if explicit_done && !has_patch && state.last_slide_spec_path.is_some() {
        let hard = state
            .last_qa
            .as_ref()
            .and_then(|q| q["hard_issues"].as_array())
            .map(Vec::len)
            .unwrap_or(0);
        if hard == 0 || state.turn + 1 >= MAX_TURNS {
            state.done = true;
            state.last_error = None;
            return save_state(workspace, short_id, page_id, &state);
        }
    }

    let prev = state
        .last_author_path
        .as_deref()
        .and_then(|p| fs::read(workspace.join(p)).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| seed_restyle_author(&prep));

    let merged = merge_restyle_author(prev, parsed);
    let slide_spec = normalize_slide_spec(&prep, &merged);

    let dir_rel = page_dir_rel(short_id, page_id);
    let author_rel = format!("{dir_rel}/author-a{attempt}.json");
    let slide_spec_rel = format!("{dir_rel}/slide-spec-a{attempt}.json");
    let single_restyle_rel = format!("{dir_rel}/restyle-a{attempt}.json");
    fs::write(
        workspace.join(&author_rel),
        serde_json::to_vec_pretty(&merged)?,
    )?;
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
    let built = pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "restyle",
            "source": prep.source_pptx,
            "spec": single_restyle_rel,
            "output": out_pptx_rel,
            "blank_output": blank_pptx_rel,
            "render_dir": render_dir_rel,
            "width": PREVIEW_WIDTH
        }),
        Some(coordinator),
    )?;
    if built["tool_success"] == false {
        state.last_error = Some(truncate_str(&built.to_string(), MAX_ERROR_CHARS));
        if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
            state.done = true;
        }
        return save_state(workspace, short_id, page_id, &state);
    }

    let slide_png = workspace.join(format!(
        "{render_dir_rel}/slide-{:03}.png",
        prep.slide_index
    ));
    let render_jpg_rel = format!("{dir_rel}/render-a{attempt}.jpg");
    if slide_png.is_file() {
        let img = image::open(&slide_png)?;
        pptx_direct::save_ruler_overlay_jpeg(
            &img.to_rgb8(),
            &workspace.join(&render_jpg_rel),
            PREVIEW_WIDTH,
            prep.slide_size_pt[0].round().max(1.0) as u32,
            prep.slide_size_pt[1].round().max(1.0) as u32,
        )?;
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

    let qa = run_restyle_qa(&prep, &slide_spec);
    state.turn += 1;
    state.last_error = None;
    state.last_author_path = Some(author_rel);
    state.last_slide_spec_path = Some(slide_spec_rel);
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

fn normalize_slide_spec(prep: &RestylePagePrep, author: &Value) -> Value {
    let mut out = Map::new();
    out.insert("slide_index".into(), json!(prep.slide_index));
    if let Some(bg) = author
        .get("background")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("background".into(), json!(bg));
    } else if let Some(bg) = &prep.background {
        out.insert("background".into(), json!(bg));
    }
    if let Some(cc) = author
        .get("canvas_color")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("canvas_color".into(), json!(cc.trim_start_matches('#')));
    }
    if let Some(shapes) = author.get("shapes").and_then(Value::as_array) {
        out.insert("shapes".into(), Value::Array(shapes.clone()));
    }
    if let Some(art) = author.get("artwork").and_then(Value::as_array) {
        out.insert("artwork".into(), Value::Array(art.clone()));
    }
    if let Some(texts) = author.get("texts").and_then(Value::as_array) {
        out.insert("texts".into(), Value::Array(texts.clone()));
    }
    Value::Object(out)
}

fn run_restyle_qa(prep: &RestylePagePrep, slide_spec: &Value) -> Value {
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
    json!({
        "text_count": texts.len(),
        "shape_count": slide_spec["shapes"].as_array().map(Vec::len).unwrap_or(0),
        "artwork_count": slide_spec["artwork"].as_array().map(Vec::len).unwrap_or(0),
        "hard_issues": hard_issues
    })
}

fn build_restyle_prompt(
    workspace: &Path,
    prep: &RestylePagePrep,
    state: &RestylePageState,
    phase: &str,
    shared_brief: &str,
) -> (Vec<String>, String) {
    let mut attachments = vec![prep.ref_ruler.clone()];
    let [sw, sh] = prep.slide_size_pt;
    let legend = if phase == "build" {
        if let Some(bg) = &prep.bg_preview {
            attachments.push(bg.clone());
            "Images: (1) target/source slide with exact point-coordinate ruler, (2) replacement blank background."
        } else {
            "Image: (1) target/source slide with exact point-coordinate ruler."
        }
    } else {
        if let Some(r) = &state.last_render_jpg {
            attachments.push(r.clone());
        }
        if let Some(b) = &state.last_blank_jpg {
            attachments.push(b.clone());
            "Images: (1) target reference with pt ruler, (2) your restyled DeckCraft render with the SAME pt ruler, (3) text-hidden anti-cheat render."
        } else {
            "Images: (1) target reference with pt ruler, (2) your restyled DeckCraft render with the SAME pt ruler."
        }
    };

    let mut prompt = if phase == "build" {
        format!(
            "Task: Restyle slide {} (`{}`) of `{}` on pure-Rust DeckCraft + VectorCraft.\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points (`units=\"pt\"`). Every `box` is `[x, y, width, height]` in points.\n\
            PRE-LOADED SOURCE TEXTS: every `shape_index` listed below is ALREADY seeded from the source `.pptx` (exact paragraphs, runs, and speaker notes preserved!). Send ONLY `upsert_texts` to reposition/restyle them (plus `canvas_color`, `shapes`, and optional `artwork` with `\"vectorize\": true` for crisp native OOXML `a:custGeom` vectors).\n\
            Schema (ONE compact minified JSON object):\n\
            {{\n\
              \"canvas_color\":\"F8F6F1\",\n\
              \"upsert_texts\":[{{\"shape_index\":0,\"box\":[x,y,w,h],\"size_pt\":24,\"color\":\"1A1A1A\",\"emphasis_color\":\"B8860B\",\"bold\":true,\"align\":\"left\",\"wrap\":false,\"font\":\"Noto Sans SC\"}}],\n\
              \"shapes\":[{{\"id\":\"card1\",\"preset\":\"roundRect\",\"box\":[x,y,w,h],\"color\":\"FFFFFF\",\"border_color\":\"C9A227\",\"border_pt\":1.2,\"z\":-10}}],\n\
              \"artwork\":[{{\"id\":\"icon1\",\"image\":\"...\",\"box\":[x,y,w,h],\"crop_px\":[cx,cy,cw,ch],\"vectorize\":true}}]\n\
            }}\n",
            prep.slide_index, prep.page_id, prep.source_pptx
        )
    } else {
        format!(
            "Task: Self-review and polish restyled slide {} (`{}`) ({phase}).\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points.\n\
            Compare Image (2) against Image (1), fix any alignment/overlap/clipping or QA `hard_issues`. If clean, reply ONLY `{{\"done\":true}}`; otherwise emit ONE compact delta patch (`upsert_texts`, `upsert_shapes`, `remove_shapes`, `upsert_artwork`, `remove_artwork`).\n",
            prep.slide_index, prep.page_id
        )
    };

    if !shared_brief.trim().is_empty() {
        prompt.push_str("\n[Restyle Brief]\n");
        prompt.push_str(shared_brief.trim());
        prompt.push('\n');
    }

    if phase == "build" {
        let compact: Vec<Value> = prep
            .source_texts
            .iter()
            .map(|st| {
                json!({
                    "shape_index": st["shape_index"],
                    "box_pt": st["box_pt"],
                    "text": st["text"]
                })
            })
            .collect();
        prompt.push_str("\n[Source Manuscript Text Shapes (preserve EVERY shape_index)]\n");
        prompt.push_str(&serde_json::to_string(&compact).unwrap_or_default());
        prompt.push('\n');
    } else {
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
    for pid in page_ids {
        let state = load_state(workspace, short_id, pid);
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
    let (render_dir, blank_pptx) = match Path::new(deliverable).parent() {
        Some(p) if !p.as_os_str().is_empty() => (
            format!("{}/{stem}-rendered", p.to_string_lossy()),
            format!("{}/{stem}-blank.pptx", p.to_string_lossy()),
        ),
        _ => (format!("{stem}-rendered"), format!("{stem}-blank.pptx")),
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

    let inspect = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "inspect", "input": deliverable }),
        Some(coordinator),
    )
    .unwrap_or(Value::Null);

    Ok(json!({
        "status": "assembled",
        "workflow": "pptx_restyle",
        "deliverable": deliverable,
        "blank_deliverable": blank_pptx,
        "render_dir": render_dir,
        "slide_count": res["slide_count"],
        "restyled_slides": res["restyled_slides"],
        "preserved_text_boxes": res["preserved_text_boxes"],
        "preserved_notes_slides": res["preserved_notes_slides"],
        "native_shapes": res["native_shapes"],
        "vectorized_shapes": res["vectorized_shapes"],
        "font_summary": inspect["font_summary"]
    }))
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
