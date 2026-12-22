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

use eyre::{Context as _, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{pptx_bridge, pptx_direct};

const PREVIEW_WIDTH: u32 = 1376;
const MAX_TURNS: u32 = 3;
const MAX_ATTEMPTS: u32 = 5;
const MAX_ERROR_CHARS: usize = 2000;
const MAX_NEXT_JOBS_BYTES: usize = 180_000;

const RESTYLE_SYSTEM_PROMPT: &str = "\
You are an editorial presentation designer & engineer restyling an existing PowerPoint deck directly on the pure-Rust DeckCraft + VectorCraft engine.\n\
Keep internal reasoning brief and decisive (under 150 words — round coordinates to the nearest 2pt, NEVER re-verify every coordinate one by one; on polish turns spend at most 3 short bullets and immediately reply {\"done\":true} if clean) and output ONLY one valid JSON object with no markdown fences.\n\
Typography rule: ALWAYS pair crisp geometric `latin_font: \"Inter\"` (for English words, acronyms, KPI numbers, symbols) with `font: \"Noto Sans SC\"` (for Chinese characters) — never render Latin/numbers in a CJK font.\n\
Visual craft rule: favor editorial restraint, generous whitespace, and hairline (`0.75pt`) dividers over heavy bordered white cards. When a replacement `background` plate is supplied, NEVER paint opaque cards or `canvas_color` over its paper grain or line-art illustrations — align transparent text and native vector data marks cleanly around the plate. When NO background plate is supplied, preserve intricate hardware/engineering line-art from the source slide via `artwork` (`image` + `crop_pt` + optional `vectorize: true`) instead of approximating detailed illustrations with crude empty rectangles.\n\
Token-budget rule: NEVER emit >30 repetitive micro-shapes (dot/rating matrices, tiled cells) individually — use ONE shape with `repeat` (`{\"cols\":5,\"dx\":12,\"filled\":4,\"empty_color\":\"none\",\"empty_border_color\":\"9E978E\"}`).\n\
Every non-empty source text shape (`shape_index`) MUST be preserved verbatim. Speaker notes are preserved automatically.";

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
    #[serde(default)]
    pub source_png: String,
    #[serde(default)]
    pub has_external_reference: bool,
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

        let source_png_rel = format!("{source_render_rel}/slide-{:03}.png", t.slide_index);
        let source_art_png_rel = format!("{source_blank_rel}/slide-{:03}.png", t.slide_index);
        let ref_img_rel = t
            .reference
            .clone()
            .unwrap_or_else(|| source_png_rel.clone());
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
            source_png: source_art_png_rel,
            has_external_reference: t.reference.is_some(),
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
#[allow(clippy::too_many_arguments)]
pub fn step_restyle(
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
            build_restyle_prompt(workspace, &prep, &state, phase, shared_brief);
        let job = json!({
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
            "temperature": temperature,
            "max_output_tokens": 16384u32,
            "output_path": expected_reply_path(short_id, pid, state.attempts),
            "state_key": format!("restyle:{pid}:{phase}:a{}", state.attempts)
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
    let slide_spec = normalize_slide_spec(workspace, &prep, &merged);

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
    let built = match pptx_bridge::run_pptx_tool(
        workspace,
        json!({
            "action": "restyle",
            "source": prep.source_pptx,
            "spec": single_restyle_rel,
            "output": out_pptx_rel,
            "blank_output": blank_pptx_rel,
            "render_dir": render_dir_rel,
            "render_pages": [prep.slide_index],
            "width": PREVIEW_WIDTH
        }),
        Some(coordinator),
    ) {
        Ok(v) if v["tool_success"] != false => v,
        Ok(v) => {
            state.last_error = Some(truncate_str(&v.to_string(), MAX_ERROR_CHARS));
            if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                state.done = true;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
        Err(err) => {
            state.last_error = Some(truncate_str(&format!("{err:#}"), MAX_ERROR_CHARS));
            if state.attempts >= MAX_ATTEMPTS && state.last_slide_spec_path.is_some() {
                state.done = true;
            }
            return save_state(workspace, short_id, page_id, &state);
        }
    };
    let _ = built;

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

    let qa = run_restyle_qa(workspace, &prep, &slide_spec);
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

    // Sanitize native shapes against `NativeShape`'s strict schema (with pure-Rust `repeat`
    // expansion) so stray model keys or out-of-range boxes never abort a build.
    let mut used_shape_ids = BTreeSet::new();
    let mut clean_shapes = Vec::new();
    if let Some(shapes) = author.get("shapes").and_then(Value::as_array) {
        let expanded = pptx_direct::expand_repeated_shapes(shapes);
        for (idx, sval) in expanded.iter().enumerate() {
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
            x = x.clamp(0.0, (sw - 1.0).max(0.0));
            y = y.clamp(0.0, (sh - 1.0).max(0.0));
            w = w.min(sw - x).max(1.0);
            h = h.min(sh - y).max(1.0);

            let base_id = sobj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("sh{:02}", idx + 1));
            let mut id = base_id.clone();
            let mut sfx = 2u32;
            while !used_shape_ids.insert(id.clone()) {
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
                pptx_direct::normalize_hex_color(raw_color)
            };
            let preset = sobj
                .get("preset")
                .and_then(Value::as_str)
                .map(pptx_direct::normalize_shape_preset)
                .unwrap_or("roundRect");

            let mut item = Map::new();
            item.insert("id".into(), json!(id));
            item.insert("preset".into(), json!(preset));
            item.insert("box".into(), json!([x, y, w, h]));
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
                item.insert(
                    "border_color".into(),
                    json!(pptx_direct::normalize_hex_color(bc)),
                );
                let bpt = sobj
                    .get("border_pt")
                    .or_else(|| sobj.get("stroke_pt"))
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(1.0)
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
    }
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
            if let Some(c) = tobj.get("color").and_then(Value::as_str) {
                item.insert("color".into(), json!(pptx_direct::normalize_hex_color(c)));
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

fn run_restyle_qa(workspace: &Path, prep: &RestylePagePrep, slide_spec: &Value) -> Value {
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
    // Check card/frame/banner borders slicing across text boxes (both horizontal and vertical).
    if let Some(shapes) = slide_spec["shapes"].as_array() {
        for sh in shapes {
            let sid = sh["id"].as_str().unwrap_or("shape");
            let preset = sh["preset"].as_str().unwrap_or("rect");
            if matches!(
                preset,
                "line" | "straightConnector1" | "bentConnector3" | "curvedConnector3"
            ) || sh.get("path").is_some()
            {
                continue;
            }
            let Some(sa) = sh["box"].as_array().filter(|a| a.len() == 4) else {
                continue;
            };
            let sb = [
                sa[0].as_f64().unwrap_or(0.0),
                sa[1].as_f64().unwrap_or(0.0),
                sa[2].as_f64().unwrap_or(0.0),
                sa[3].as_f64().unwrap_or(0.0),
            ];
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
    // When a blank background plate with pre-drawn line-art is attached, flag text boxes
    // that sit directly on top of dark line-art strokes in the background plate.
    if let Some(bg_rel) = &prep.background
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
        let bg_guidance = if prep.background.is_some() {
            "BACKGROUND PLATE ATTACHED: Image (2) is ALREADY installed as the full-bleed slide background (paper grain + pre-drawn engineering line-art). Do NOT emit `canvas_color` and do NOT cover the pre-drawn illustrations or paper texture with opaque white cards. Add ONLY native vector data marks (bars, dots, connectors, hairlines, pills) and align text cleanly around the background art.\n"
        } else {
            "STANDALONE RESTYLE (NO EXTERNAL BACKGROUND): Prefer refined editorial restraint (subtle warm neutral `canvas_color`, `0.75pt` hairlines, whitespace separation rather than heavy boxed cards). To preserve intricate technical line-art/hardware icons from the source slide, add `artwork` items referencing the TEXT-FREE source plate `\"image\":\"{src}\"` with `\"crop_pt\":[x,y,w,h]` in the EXACT `960×540 pt` ruler coordinates (keep `\"vectorize\":false` for fine 1px line-art illustrations so thin lines stay razor-sharp; use `\"vectorize\":true` only for bold solid-filled flat shapes/badges).\n"
        }
        .replace("{src}", &prep.source_png);
        let layout_note = if prep.has_external_reference {
            "EXTERNAL TARGET LAYOUT: Image (1) is a NEW target design whose layout differs from the old source `.pptx`! Do NOT keep old source coordinates — reposition EVERY `shape_index` via `upsert_texts` to its EXACT new `[x, y, w, h]` coordinates read from Image (1)'s pt ruler so text NEVER collides with the pre-drawn line-art in Image (2).\n"
        } else {
            ""
        };
        format!(
            "Task: Restyle slide {} (`{}`) of `{}` on pure-Rust DeckCraft + VectorCraft.\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points (`units=\"pt\"`). Every `box` is `[x, y, width, height]` in points.\n\
            {bg_guidance}\
            {layout_note}\
            PRE-LOADED SOURCE TEXTS: every `shape_index` listed below is ALREADY seeded with its original paragraphs/runs (and speaker notes are preserved verbatim). Use `latin_font:\"Inter\"` + `font:\"Noto Sans SC\"` for crisp Latin/CJK typography; send ONLY `upsert_texts` to reposition/restyle them, plus native `shapes` and optional `artwork`.\n\
            Schema (ONE compact minified JSON object):\n\
            {{\n\
              \"canvas_color\":\"F2F0ED\",\n\
              \"upsert_texts\":[{{\"shape_index\":0,\"box\":[x,y,w,h],\"size_pt\":24,\"color\":\"352F2D\",\"emphasis_color\":\"86534A\",\"bold\":true,\"align\":\"left\",\"wrap\":true,\"latin_font\":\"Inter\",\"font\":\"Noto Sans SC\"}}],\n\
              \"shapes\":[{{\"id\":\"rule1\",\"preset\":\"rect\",\"box\":[24,62,912,0.75],\"color\":\"ACA198\",\"z\":-10}},{{\"id\":\"dots1\",\"preset\":\"ellipse\",\"box\":[420,210,9,9],\"color\":\"2D5A7B\",\"repeat\":{{\"cols\":5,\"dx\":14,\"filled\":4,\"empty_color\":\"none\",\"empty_border_color\":\"9E978E\"}}}}],\n\
              \"artwork\":[{{\"id\":\"icon1\",\"image\":\"{}\",\"box\":[x,y,w,h],\"crop_pt\":[x,y,w,h],\"vectorize\":true}}]\n\
            }}\n",
            prep.slide_index, prep.page_id, prep.source_pptx, prep.source_png
        )
    } else {
        format!(
            "Task: Self-review and polish restyled slide {} (`{}`) ({phase}).\n\
            {legend}\n\
            Slide size: `{sw} × {sh}` points.\n\
            Compare Image (2) against Image (1), fix any alignment/overlap/clipping or QA `hard_issues`. Spend at most 3 short bullets thinking; if clean, immediately reply ONLY `{{\"done\":true}}`; otherwise emit ONE compact delta patch (`upsert_texts`, `upsert_shapes`, `remove_shapes`, `upsert_artwork`, `remove_artwork`).\n",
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
                let mut m = Map::new();
                m.insert("shape_index".into(), st["shape_index"].clone());
                if !prep.has_external_reference {
                    m.insert("box_pt".into(), st["box_pt"].clone());
                }
                if let Some(sz) = st.get("size_pt").filter(|v| !v.is_null()) {
                    m.insert("sz".into(), sz.clone());
                }
                if !prep.has_external_reference
                    && let Some(col) = st.get("color").and_then(Value::as_str)
                {
                    m.insert("col".into(), json!(col));
                }
                if st.get("bold").and_then(Value::as_bool) == Some(true) {
                    m.insert("b".into(), json!(true));
                }
                m.insert("text".into(), st["text"].clone());
                Value::Object(m)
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
            source_png: ".octos/restyle/x/source-rendered/slide-007.png".into(),
            has_external_reference: false,
            ref_ruler: ".octos/restyle/x/S07/ref-ruler.jpg".into(),
            background: None,
            bg_preview: None,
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
        let qa = run_restyle_qa(Path::new("."), &prep, &spec);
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
}
