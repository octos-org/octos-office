//! Generic 3-verb MCP workflow driver (`op: prepare | next | finalize`) for `octos-office`.
//!
//! `octos-harness` owns only the domain-agnostic role-isolated execution loop (`workflow_run`),
//! while `octos-office` owns the domain semantics for each office workflow kind (starting with
//! `pptx_editable`, extensible to `xlsx_model` / `docx_report` with zero changes to Octos core).

use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path};

use eyre::{Context as _, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{pptx_bridge, pptx_direct, pptx_packed, pptx_restyle};

const META_PATH: &str = ".octos/office-workflow-meta.json";
const PEER_BATCH_PATH: &str = ".octos/pptx-peer-batch.json";
const DEFAULT_MAX_ROUNDS: u32 = 16;
const DIRECT_MAX_ROUNDS: u32 = 12;
const DEFAULT_MAX_CALLS_PER_TURN: u32 = 80;
const MODE_DIRECT: &str = "direct";
const MODE_PACKED: &str = "packed";
const MODE_AGENTIC: &str = "agentic";

pub fn workflow_driver_definition() -> Value {
    json!({
        "name": "workflow_driver",
        "description": "Generic multi-role workflow driver for octos-office. Supports workflow=\"pptx_editable\" (raw-image or paired-background to editable PPTX) and workflow=\"pptx_restyle\" (lossless DeckCraft + VectorCraft restyling of an existing .pptx preserving exact text runs and speaker notes). Driven by octos-harness `workflow_run` via op=prepare|next|finalize.",
        "inputSchema": {
            "type": "object",
            "required": ["op", "workflow"],
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["prepare", "next", "finalize"],
                    "description": "Generic workflow lifecycle verb."
                },
                "workflow": {
                    "type": "string",
                    "enum": ["pptx_editable", "pptx_restyle"],
                    "description": "Domain workflow type."
                },
                "workflow_id": {
                    "type": "string",
                    "description": "Workflow run ID returned by op=prepare."
                },
                "coordinator": {
                    "type": "string",
                    "description": "Fallback coordinator identity if host env is unset."
                },
                "tool_prefix": {
                    "type": "string",
                    "description": "MCP tool name prefix used by the host (e.g. 'mcp__office__')."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional max number of jobs to return from op=next (caps response size for large decks)."
                },
                "exclude_items": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of item IDs already in-flight or stalled to omit from op=next."
                },
                "input": {
                    "type": "object",
                    "description": "Workflow-specific payload for op=prepare."
                }
            }
        }
    })
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PptxPageInput {
    id: String,
    reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    background: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PptxPrepareInput {
    pages: Vec<PptxPageInput>,
    deliverable: String,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    min_score: Option<u8>,
    #[serde(default)]
    require_final_review: bool,
    /// Execution mode: `"direct"` (default, fast Codex-style single-owner
    /// DeckCraft builder with pixel coordinate ruler + 2–3 turn visual self-polish),
    /// `"packed"` (3-role Maker/Reviewer/Arbitrator gate), or `"agentic"`.
    #[serde(default)]
    mode: Option<String>,
    /// Optional model reasoning effort override (`"off"`, `"low"`, `"medium"`, `"high"`).
    /// Defaults to `"low"` in `direct` mode (2-turn build+polish with bounded output budget).
    #[serde(default)]
    effort: Option<String>,
    /// Optional sampling temperature override for worker turns (defaults to `0.6` so
    /// reasoning models that ignore `effort="low"/"off"` avoid greedy repetition loops).
    #[serde(default)]
    temperature: Option<f64>,
}

fn default_mode() -> String {
    MODE_DIRECT.to_string()
}

fn default_effort() -> String {
    "low".to_string()
}

fn default_temperature() -> f64 {
    0.6
}

fn default_min_score() -> u8 {
    95
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RestylePrepareInput {
    source: String,
    deliverable: String,
    #[serde(default)]
    pages: Vec<pptx_restyle::RestylePageInput>,
    #[serde(default)]
    instructions: String,
    /// Restyle authoring mode: `"code"` (default, pure-Rust Edition 2024 code generation via
    /// `restyle_sdk.rs` + `rustc` + strict pure-Rust audits) or `"json"` (legacy JSON delta patch).
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    temperature: Option<f64>,
    #[serde(default)]
    min_score: Option<u8>,
    /// Keep author build/repair turns strictly text-only (no image attachments), using an
    /// automatic visual `Plan` pass (or caller-supplied `layout_notes` + `cluster_labels`)
    /// plus visual judge coordinate fixes.
    #[serde(default)]
    author_text_only: bool,
    /// Audit each slide blindly against the original source PPTX render, clean blank plate,
    /// and verbatim manuscript (hiding any Stage-1 concept `design`/`reference` image from
    /// the visual judge so factual discrepancies in concept art are caught).
    #[serde(default)]
    blind_judge: bool,
}

#[derive(Debug, Deserialize, Serialize)]
struct WorkflowMeta {
    workflow: String,
    workflow_id: String,
    coordinator: String,
    deliverable: String,
    #[serde(default)]
    source: Option<String>,
    require_final_review: bool,
    tool_prefix: String,
    pages: Vec<String>,
    final_reviewer: String,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default = "default_effort")]
    effort: String,
    #[serde(default = "default_temperature")]
    temperature: f64,
    #[serde(default)]
    instructions: String,
    #[serde(default = "default_min_score")]
    min_score: u8,
    #[serde(default)]
    author_text_only: bool,
    #[serde(default)]
    blind_judge: bool,
}

pub fn call_workflow_driver(workspace: &Path, args: Value) -> Value {
    match dispatch(workspace, args) {
        Ok(val) => json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&val).unwrap_or_default() }],
            "isError": false
        }),
        Err(err) => json!({
            "content": [{ "type": "text", "text": format!("{err:#}") }],
            "isError": true
        }),
    }
}

fn dispatch(workspace: &Path, args: Value) -> Result<Value> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| eyre!("workflow_driver requires string `op` (prepare|next|finalize)"))?;
    let workflow = args
        .get("workflow")
        .and_then(Value::as_str)
        .ok_or_else(|| eyre!("workflow_driver requires string `workflow`"))?;

    match workflow {
        "pptx_editable" => match op {
            "prepare" => pptx_prepare(workspace, &args),
            "next" => pptx_next(workspace, &args),
            "finalize" => pptx_finalize(workspace, &args),
            other => bail!("unsupported workflow_driver op `{other}`"),
        },
        "pptx_restyle" => match op {
            "prepare" => restyle_prepare(workspace, &args),
            "next" => restyle_next(workspace, &args),
            "finalize" => restyle_finalize(workspace, &args),
            other => bail!("unsupported workflow_driver op `{other}`"),
        },
        other => bail!("unsupported workflow `{other}`; supported: pptx_editable, pptx_restyle"),
    }
}

fn resolve_coordinator(args: &Value) -> Result<String> {
    pptx_bridge::host_identity(None)
        .or_else(|| {
            args.get("coordinator")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .ok_or_else(|| {
            eyre!("workflow_driver requires coordinator identity via host env or `coordinator`")
        })
}

fn is_safe_relative(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.contains(['\\', ':'])
        && Path::new(raw)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn hash_workspace_file(canon_root: &Path, rel: &str) -> Result<String> {
    if !is_safe_relative(rel) {
        bail!("path `{rel}` must be a clean workspace-relative path");
    }
    let full = canon_root.join(rel);
    let canon = full
        .canonicalize()
        .wrap_err_with(|| format!("required workflow input `{rel}` does not exist"))?;
    if !canon.starts_with(canon_root) || !canon.is_file() {
        bail!("input `{rel}` must be a regular file inside the workspace");
    }
    let bytes = std::fs::read(&canon).wrap_err_with(|| format!("read `{rel}`"))?;
    Ok(sha256_hex(&bytes))
}

fn pptx_prepare(workspace: &Path, args: &Value) -> Result<Value> {
    let coordinator = resolve_coordinator(args)?;
    let tool_prefix = args
        .get("tool_prefix")
        .and_then(Value::as_str)
        .unwrap_or("mcp__office__")
        .to_string();
    let raw_input = args
        .get("input")
        .cloned()
        .ok_or_else(|| eyre!("op=prepare requires `input` object"))?;
    let req: PptxPrepareInput =
        serde_json::from_value(raw_input).wrap_err("invalid pptx_editable prepare input")?;

    if !is_safe_relative(&req.deliverable)
        || Path::new(&req.deliverable).starts_with(".octos")
        || !req.deliverable.to_ascii_lowercase().ends_with(".pptx")
    {
        bail!("deliverable must be a workspace-relative .pptx path outside .octos");
    }
    if req.pages.is_empty() || req.min_score.is_some_and(|s| s > 100) {
        bail!("pages must be non-empty and min_score <= 100");
    }

    let canon_root = workspace
        .canonicalize()
        .wrap_err("canonicalize workspace")?;
    let mut seen_ids = HashSet::new();
    for page in &req.pages {
        if page.id.is_empty()
            || page.id.len() > 64
            || !page
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || !seen_ids.insert(page.id.to_ascii_lowercase())
        {
            bail!("invalid or duplicate page id `{}`", page.id);
        }
    }

    let run = sha256_hex(
        serde_json::to_vec(&json!([
            "pptx_editable",
            &coordinator,
            canon_root.to_string_lossy(),
            &req.deliverable
        ]))?
        .as_slice(),
    );
    let short = &run[..16];

    let mode = match req.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None | Some(MODE_DIRECT) => MODE_DIRECT.to_string(),
        Some(MODE_PACKED) => MODE_PACKED.to_string(),
        Some(MODE_AGENTIC) => MODE_AGENTIC.to_string(),
        Some(other) => bail!("unsupported mode `{other}`; supported: direct, packed, agentic"),
    };
    let effort = req
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| matches!(*s, "off" | "low" | "medium" | "high" | "max"))
        .map(str::to_string)
        .unwrap_or_else(default_effort);
    let temperature = req
        .temperature
        .filter(|t| t.is_finite() && (0.0..=2.0).contains(t))
        .unwrap_or_else(default_temperature);
    let min_score = req
        .min_score
        .unwrap_or(if mode == MODE_DIRECT { 90 } else { 95 });

    let mut rows = Vec::with_capacity(req.pages.len());
    let mut page_ids = Vec::with_capacity(req.pages.len());
    let mut first_reviewer = String::new();
    let mut page_hashes: Vec<(String, Option<(String, String)>)> =
        Vec::with_capacity(req.pages.len());

    for page in &req.pages {
        let mut unique_paths = BTreeSet::new();
        unique_paths.insert(page.reference.as_str());
        if let Some(bg) = page.background.as_deref() {
            unique_paths.insert(bg);
        }
        for extra in &page.inputs {
            unique_paths.insert(extra.as_str());
        }

        let mut pinned_inputs = Vec::with_capacity(unique_paths.len());
        for path in unique_paths {
            if path == req.deliverable {
                bail!("input `{path}` cannot equal deliverable");
            }
            let sha = hash_workspace_file(&canon_root, path)?;
            pinned_inputs.push(json!({
                "path": path,
                "sha256": sha,
                "required": true
            }));
        }

        let bound_file = |p: &str| -> Result<Value> {
            let entry = pinned_inputs
                .iter()
                .find(|v| v["path"].as_str() == Some(p))
                .ok_or_else(|| eyre!("missing hash binding for `{p}`"))?;
            Ok(json!({ "path": p, "sha256": entry["sha256"] }))
        };

        let ref_bound = bound_file(&page.reference)?;
        let ref_sha = ref_bound["sha256"].as_str().unwrap_or("").to_string();
        let bg_pair = match &page.background {
            Some(bg) => {
                let b = bound_file(bg)?;
                Some((bg.clone(), b["sha256"].as_str().unwrap_or("").to_string()))
            }
            None => None,
        };
        page_hashes.push((ref_sha, bg_pair));

        let maker = format!("session:wf-{short}-{}-maker", page.id);
        let reviewer = format!("session:wf-{short}-{}-reviewer", page.id);
        if first_reviewer.is_empty() {
            first_reviewer = reviewer.clone();
        }
        let base = format!(".octos/page-work/{short}/{}", page.id);
        let mut row = json!({
            "id": page.id,
            "reference": ref_bound,
            "inputs": pinned_inputs,
            "maker_session": maker,
            "reviewer_session": reviewer,
            "candidate": format!("{base}/candidate.json"),
            "review": format!("{base}/review.json")
        });
        if let Some(bg) = &page.background {
            row["approved_background"] = bound_file(bg)?;
        }
        rows.push(row);
        page_ids.push(page.id.clone());
    }

    let mut plan = json!({
        "schema_version": 2,
        "coordinator_session": coordinator,
        "pages": rows,
        "shared_brief": req.instructions,
        "min_score": min_score,
        "rubric": {
            "content": 20,
            "editability": 20,
            "typography": 20,
            "readability": 15,
            "fidelity": 15,
            "sources": 10
        }
    });
    if req.require_final_review {
        plan["require_final_review"] = json!(true);
    }

    let mut prepare_req = json!({
        "action": "page_workflow_prepare",
        "task_id": run,
        "stagnant_attempts": 2,
        "deliverables": [req.deliverable],
        "page_plan": plan
    });
    if req.pages.len() == 1 {
        let page_id = &req.pages[0].id;
        prepare_req["arbiter_agent"] = json!(format!("session:wf-{short}-{page_id}-arbiter"));
    }

    if mode == MODE_DIRECT {
        let prep_specs: Vec<pptx_direct::DirectPrepareSpec<'_>> = req
            .pages
            .iter()
            .zip(page_hashes.iter())
            .map(
                |(page, (ref_sha, bg_pair))| pptx_direct::DirectPrepareSpec {
                    id: &page.id,
                    reference: &page.reference,
                    ref_sha256: ref_sha,
                    background: bg_pair.as_ref().map(|(p, s)| (p.as_str(), s.as_str())),
                    inputs: &page.inputs,
                },
            )
            .collect();
        pptx_direct::prepare_pages(&canon_root, short, &coordinator, &prep_specs)?;

        let meta = WorkflowMeta {
            workflow: "pptx_editable".into(),
            workflow_id: run.clone(),
            coordinator,
            deliverable: req.deliverable.clone(),
            source: None,
            require_final_review: false,
            tool_prefix,
            pages: page_ids.clone(),
            final_reviewer: first_reviewer,
            mode: mode.clone(),
            effort,
            temperature,
            instructions: req.instructions,
            min_score,
            author_text_only: false,
            blind_judge: false,
        };
        let meta_full = canon_root.join(META_PATH);
        if let Some(parent) = meta_full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&meta_full, serde_json::to_vec_pretty(&meta)?)?;

        return Ok(json!({
            "workflow_id": run,
            "status": "ready",
            "mode": mode,
            "deliverable": req.deliverable,
            "items": page_ids,
            "max_rounds": DIRECT_MAX_ROUNDS,
            "max_calls_per_turn": 2
        }));
    }

    let prepared = pptx_bridge::run_pptx_tool(workspace, prepare_req, Some(&coordinator))?;
    if prepared["tool_success"] == false {
        bail!("page_workflow_prepare failed: {prepared}");
    }

    if mode == MODE_PACKED {
        let prep_specs: Vec<pptx_packed::PagePrepareSpec<'_>> = req
            .pages
            .iter()
            .zip(page_hashes.iter())
            .map(|(page, (ref_sha, bg_pair))| pptx_packed::PagePrepareSpec {
                id: &page.id,
                reference: &page.reference,
                ref_sha256: ref_sha,
                background: bg_pair.as_ref().map(|(p, s)| (p.as_str(), s.as_str())),
                inputs: &page.inputs,
            })
            .collect();
        pptx_packed::prepare_pages(&canon_root, short, &coordinator, &prep_specs)?;
    }

    let meta = WorkflowMeta {
        workflow: "pptx_editable".into(),
        workflow_id: run.clone(),
        coordinator,
        deliverable: req.deliverable.clone(),
        source: None,
        require_final_review: req.require_final_review,
        tool_prefix,
        pages: page_ids.clone(),
        final_reviewer: first_reviewer,
        mode: mode.clone(),
        effort,
        temperature,
        instructions: req.instructions,
        min_score,
        author_text_only: false,
        blind_judge: false,
    };
    let meta_full = canon_root.join(META_PATH);
    if let Some(parent) = meta_full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&meta_full, serde_json::to_vec_pretty(&meta)?)?;

    Ok(json!({
        "workflow_id": run,
        "status": "ready",
        "mode": mode,
        "deliverable": req.deliverable,
        "items": page_ids,
        "max_rounds": if mode == MODE_DIRECT { DIRECT_MAX_ROUNDS } else { DEFAULT_MAX_ROUNDS },
        "max_calls_per_turn": if mode == MODE_PACKED || mode == MODE_DIRECT { 2 } else { DEFAULT_MAX_CALLS_PER_TURN }
    }))
}

fn load_meta(workspace: &Path) -> Result<WorkflowMeta> {
    let path = workspace.join(META_PATH);
    let raw = std::fs::read(&path)
        .wrap_err_with(|| format!("missing workflow metadata at {}", path.display()))?;
    serde_json::from_slice(&raw).wrap_err("parse office-workflow-meta.json")
}

fn parse_next_batch_filters(args: &Value) -> (Option<usize>, HashSet<String>) {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| n as usize);
    let exclude = args
        .get("exclude_items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    (limit, exclude)
}

fn pptx_next(workspace: &Path, args: &Value) -> Result<Value> {
    let meta = load_meta(workspace)?;
    let coordinator = resolve_coordinator(args).unwrap_or_else(|_| meta.coordinator.clone());
    let short_id = &meta.workflow_id[..meta.workflow_id.len().min(16)];
    let (limit, exclude_items) = parse_next_batch_filters(args);

    if meta.mode == MODE_DIRECT {
        return pptx_direct::step_direct(
            workspace,
            short_id,
            &coordinator,
            &meta.pages,
            &meta.instructions,
            &meta.effort,
            meta.temperature,
            meta.min_score,
            limit,
            &exclude_items,
        );
    }

    let tool_prefix = args
        .get("tool_prefix")
        .and_then(Value::as_str)
        .unwrap_or(&meta.tool_prefix);
    let pptx_tool_name = format!("{tool_prefix}pptx_tool");

    let mut assignments = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "page_assignments" }),
        Some(&coordinator),
    )?;
    let batch_path = workspace.join(PEER_BATCH_PATH);
    let mut batch: Value = serde_json::from_slice(&std::fs::read(&batch_path)?)
        .wrap_err("read .octos/pptx-peer-batch.json")?;
    let mut raw_jobs = batch["jobs"].as_array().cloned().unwrap_or_default();

    if meta.mode == MODE_PACKED
        && pptx_packed::consume_completed_replies(workspace, short_id, &raw_jobs)?
    {
        assignments = pptx_bridge::run_pptx_tool(
            workspace,
            json!({ "action": "page_assignments" }),
            Some(&coordinator),
        )?;
        batch = serde_json::from_slice(&std::fs::read(&batch_path)?)
            .wrap_err("read updated .octos/pptx-peer-batch.json")?;
        raw_jobs = batch["jobs"].as_array().cloned().unwrap_or_default();
    }

    let gate = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "page_gate" }),
        Some(&coordinator),
    )?;

    let allowed_tools = json!([
        "read_file",
        "write_file",
        "edit_file",
        "apply_patch",
        "search",
        pptx_tool_name
    ]);

    let mut jobs = if meta.mode == MODE_PACKED {
        pptx_packed::build_packed_jobs(
            workspace,
            short_id,
            &meta.instructions,
            meta.min_score,
            &raw_jobs,
        )?
    } else {
        let mut out = Vec::with_capacity(raw_jobs.len());
        for job in raw_jobs {
            let page = job["page"].as_str().unwrap_or("").to_string();
            let phase = job["phase"].as_str().unwrap_or("").to_string();
            let peer = job["peer"].as_str().unwrap_or("").to_string();
            let message = job["message"].as_str().unwrap_or("");
            let cand_sha = job["candidate_sha256"].as_str().unwrap_or("-");
            let rev_sha = job["review_sha256"].as_str().unwrap_or("-");
            let role = match phase.as_str() {
                "make" | "repair" => "maker",
                "review" => "reviewer",
                "arbitrate" => "arbiter",
                other => other,
            };
            // Serialize only jobs targeting the exact same peer identity (e.g. an arbiter
            // that shares a reviewer's identity); distinct page reviewers run in parallel.
            let serial_group = Some(peer.clone());
            let adapted_prompt = format!(
                "[Octos Workflow Runtime]\n\
                - Call `{pptx_tool_name}` for all PPTX actions (your host role identity is already bound automatically).\n\
                - The workflow runner automatically routes the next phase once you complete your action (`cycle` with `publish_candidate: true` / `page_publish` for maker/repair; `page_review_submit` for reviewer; `page_repair_decide` for arbiter). Do NOT look for or call `peer_publish` — finish immediately with a concise summary once the action succeeds.\n\
                - Fast low-turn discipline: `cycle` (width 1376) auto-attaches compact `review-overview.jpg`; use `review_sheet` (with `.jpg` output and normalized 0..1 boxes) to inspect suspect regions in 1–2 batched calls rather than opening multi-MB PNGs one by one; batch all edits in one `patch` + `cycle`.\n\n\
                {message}"
            );
            out.push(json!({
                "item": page,
                "phase": phase,
                "role": role,
                "identity": peer,
                "serial_group": serial_group,
                "prompt": adapted_prompt,
                "allowed_tools": allowed_tools,
                "max_model_calls": DEFAULT_MAX_CALLS_PER_TURN,
                "state_key": format!("{phase}:{cand_sha}:{rev_sha}")
            }));
        }
        out
    };

    let all_complete = gate["pages"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty() && rows.iter().all(|r| r["work_stage"] == "complete"));

    if all_complete && jobs.is_empty() {
        if meta.require_final_review {
            // Check if final assembly + independent review are already recorded.
            let assembled = pptx_bridge::run_pptx_tool(
                workspace,
                json!({ "action": "page_assemble", "output": meta.deliverable }),
                Some(&coordinator),
            )?;
            let receipt_path = assembled["receipt"]["path"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let render_dir = final_render_dir(&meta.deliverable);
            let render_receipt_path = format!("{render_dir}/render.json");
            if !workspace.join(&render_receipt_path).is_file() {
                let _ = pptx_bridge::run_pptx_tool(
                    workspace,
                    json!({
                        "action": "render",
                        "input": meta.deliverable,
                        "assembly": receipt_path,
                        "output": render_dir,
                        "width": 1376
                    }),
                    Some(&coordinator),
                )?;
            }
            let status = pptx_bridge::run_pptx_tool(
                workspace,
                json!({ "action": "evidence_status" }),
                Some(&coordinator),
            )?;
            let already_reviewed = status["assembled_review_accepted"] == true;
            if !already_reviewed {
                let prompt = format!(
                    "[Octos Workflow Runtime — Independent Final Deck Review]\n\
                    - Call `{pptx_tool_name}` with your bound independent reviewer identity.\n\
                    - Inspect the assembled deck `{}` and its rendered slides in `{render_dir}` (receipt `{render_receipt_path}`) using `review_sheet`.\n\
                    - Submit your final verdict using `assembly_review_submit` referencing assembly receipt `{receipt_path}` and render receipt `{render_receipt_path}`, then finish immediately.",
                    meta.deliverable
                );
                jobs.push(json!({
                    "item": "__final_deck__",
                    "phase": "final_review",
                    "role": "final_reviewer",
                    "identity": meta.final_reviewer,
                    "serial_group": "reviewer",
                    "prompt": prompt,
                    "allowed_tools": allowed_tools,
                    "max_model_calls": 20,
                    "state_key": format!("final_review:{receipt_path}")
                }));
                return Ok(json!({
                    "done": false,
                    "blocked": false,
                    "jobs": jobs,
                    "summary": gate
                }));
            }
        }
        return Ok(json!({
            "done": true,
            "blocked": false,
            "jobs": [],
            "summary": gate
        }));
    }

    let total_unfiltered = jobs.len();
    if !exclude_items.is_empty() {
        jobs.retain(|j| {
            j.get("item")
                .and_then(Value::as_str)
                .is_none_or(|id| !exclude_items.contains(id))
        });
    }
    let excluded_count = total_unfiltered.saturating_sub(jobs.len());
    if let Some(max) = limit
        && jobs.len() > max
    {
        jobs.truncate(max);
    }
    let blocked = jobs.is_empty() && excluded_count == 0 && !all_complete;
    Ok(json!({
        "done": false,
        "blocked": blocked,
        "jobs": jobs,
        "specialist_pages": assignments["specialist_pages"],
        "summary": gate
    }))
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

fn pptx_finalize(workspace: &Path, args: &Value) -> Result<Value> {
    let meta = load_meta(workspace)?;
    let coordinator = resolve_coordinator(args).unwrap_or_else(|_| meta.coordinator.clone());

    if meta.mode == MODE_DIRECT {
        let short_id = &meta.workflow_id[..meta.workflow_id.len().min(16)];
        return pptx_direct::finalize_direct(
            workspace,
            short_id,
            &coordinator,
            &meta.pages,
            &meta.deliverable,
        );
    }

    let assembled = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "page_assemble", "output": meta.deliverable }),
        Some(&coordinator),
    )?;
    let receipt_path = assembled["receipt"]["path"]
        .as_str()
        .ok_or_else(|| eyre!("page_assemble did not return receipt.path: {assembled}"))?
        .to_string();

    let render_dir = final_render_dir(&meta.deliverable);
    let render_receipt_path = format!("{render_dir}/render.json");
    let renders = if workspace.join(&render_receipt_path).is_file() {
        serde_json::from_slice(&std::fs::read(workspace.join(&render_receipt_path))?)?
    } else {
        pptx_bridge::run_pptx_tool(
            workspace,
            json!({
                "action": "render",
                "input": meta.deliverable,
                "assembly": receipt_path,
                "output": render_dir,
                "width": 1376
            }),
            Some(&coordinator),
        )?
    };

    let qa_path = format!(
        ".octos/assembled-qa-{}.json",
        &meta.workflow_id[..meta.workflow_id.len().min(12)]
    );
    let evidence = if !meta.require_final_review {
        Some(
            pptx_bridge::run_pptx_tool(
                workspace,
                json!({
                    "action": "evidence_assembled",
                    "assembly": receipt_path,
                    "qa": qa_path
                }),
                Some(&coordinator),
            )
            .unwrap_or_else(|e| json!({ "error": format!("{e:#}") })),
        )
    } else {
        None
    };

    let gate = pptx_bridge::run_pptx_tool(
        workspace,
        json!({ "action": "page_gate" }),
        Some(&coordinator),
    )?;

    Ok(json!({
        "status": "assembled",
        "workflow_id": meta.workflow_id,
        "deliverable": meta.deliverable,
        "assembly": assembled,
        "renders": renders,
        "evidence": evidence,
        "summary": gate
    }))
}

fn restyle_prepare(workspace: &Path, args: &Value) -> Result<Value> {
    let coordinator = resolve_coordinator(args)?;
    let tool_prefix = args
        .get("tool_prefix")
        .and_then(Value::as_str)
        .unwrap_or("mcp__office__")
        .to_string();
    let raw_input = args
        .get("input")
        .cloned()
        .ok_or_else(|| eyre!("op=prepare requires `input` object"))?;
    let req: RestylePrepareInput =
        serde_json::from_value(raw_input).wrap_err("invalid pptx_restyle prepare input")?;

    if !is_safe_relative(&req.source) || !req.source.to_ascii_lowercase().ends_with(".pptx") {
        bail!("source must be a workspace-relative .pptx path");
    }
    if !is_safe_relative(&req.deliverable)
        || Path::new(&req.deliverable).starts_with(".octos")
        || !req.deliverable.to_ascii_lowercase().ends_with(".pptx")
        || req.deliverable == req.source
    {
        bail!(
            "deliverable must be a workspace-relative .pptx path outside .octos and distinct from source"
        );
    }
    let canon_root = workspace
        .canonicalize()
        .wrap_err("canonicalize workspace")?;
    let _ = hash_workspace_file(&canon_root, &req.source)?;
    for p in &req.pages {
        if let Some(r) = &p.reference {
            let _ = hash_workspace_file(&canon_root, r)?;
        }
        if let Some(d) = &p.design {
            let _ = hash_workspace_file(&canon_root, d)?;
        }
        if let Some(bg) = &p.background {
            let _ = hash_workspace_file(&canon_root, bg)?;
        }
    }

    let run = sha256_hex(
        serde_json::to_vec(&json!([
            "pptx_restyle",
            &coordinator,
            canon_root.to_string_lossy(),
            &req.source,
            &req.deliverable
        ]))?
        .as_slice(),
    );
    let short = &run[..16];
    let effort = req
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| matches!(*s, "off" | "low" | "medium" | "high" | "max"))
        .map(str::to_string)
        .unwrap_or_else(default_effort);
    let temperature = req
        .temperature
        .filter(|t| t.is_finite() && (0.0..=2.0).contains(t))
        .unwrap_or_else(default_temperature);

    let mode = match req.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None | Some(pptx_restyle::MODE_CODE) => pptx_restyle::MODE_CODE.to_string(),
        Some(pptx_restyle::MODE_JSON) => pptx_restyle::MODE_JSON.to_string(),
        Some(other) => bail!("unsupported pptx_restyle mode `{other}`; supported: code, json"),
    };
    let page_ids = pptx_restyle::prepare_restyle(
        &canon_root,
        short,
        &coordinator,
        &req.source,
        &req.pages,
        &mode,
        req.author_text_only,
    )?;

    let meta = WorkflowMeta {
        workflow: "pptx_restyle".into(),
        workflow_id: run.clone(),
        coordinator,
        deliverable: req.deliverable.clone(),
        source: Some(req.source.clone()),
        require_final_review: false,
        tool_prefix,
        pages: page_ids.clone(),
        final_reviewer: String::new(),
        mode: mode.clone(),
        effort,
        temperature,
        instructions: req.instructions,
        min_score: req
            .min_score
            .map(|s| s.clamp(50, 100))
            .unwrap_or_else(default_min_score),
        author_text_only: req.author_text_only,
        blind_judge: req.blind_judge,
    };
    let meta_full = canon_root.join(META_PATH);
    if let Some(parent) = meta_full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&meta_full, serde_json::to_vec_pretty(&meta)?)?;

    Ok(json!({
        "workflow_id": run,
        "status": "ready",
        "workflow": "pptx_restyle",
        "mode": mode,
        "author_text_only": req.author_text_only,
        "blind_judge": req.blind_judge,
        "source": req.source,
        "deliverable": req.deliverable,
        "items": page_ids,
        "max_rounds": DIRECT_MAX_ROUNDS,
        "max_calls_per_turn": 2
    }))
}

fn restyle_next(workspace: &Path, args: &Value) -> Result<Value> {
    let meta = load_meta(workspace)?;
    let coordinator = resolve_coordinator(args).unwrap_or_else(|_| meta.coordinator.clone());
    let short_id = &meta.workflow_id[..meta.workflow_id.len().min(16)];
    let (limit, exclude_items) = parse_next_batch_filters(args);
    let mode = if meta.mode == pptx_restyle::MODE_CODE {
        pptx_restyle::MODE_CODE
    } else {
        pptx_restyle::MODE_JSON
    };
    pptx_restyle::step_restyle(
        workspace,
        short_id,
        &coordinator,
        &meta.pages,
        pptx_restyle::RestyleRunOptions {
            mode,
            shared_brief: &meta.instructions,
            effort: &meta.effort,
            temperature: meta.temperature,
            min_score: meta.min_score,
            author_text_only: meta.author_text_only,
            blind_judge: meta.blind_judge,
        },
        limit,
        &exclude_items,
    )
}

fn restyle_finalize(workspace: &Path, args: &Value) -> Result<Value> {
    let meta = load_meta(workspace)?;
    let coordinator = resolve_coordinator(args).unwrap_or_else(|_| meta.coordinator.clone());
    let short_id = &meta.workflow_id[..meta.workflow_id.len().min(16)];
    let source = meta
        .source
        .as_deref()
        .ok_or_else(|| eyre!("restyle metadata missing source path"))?;
    pptx_restyle::finalize_restyle(
        workspace,
        short_id,
        &coordinator,
        source,
        &meta.pages,
        &meta.deliverable,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn pptx_workflow_driver_agentic_mode_emits_tool_enabled_maker_job() {
        let dir =
            std::env::temp_dir().join(format!("octos-office-wf-agentic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let ref_img = dir.join("ref.png");
        let bg_img = dir.join("bg.png");
        RgbImage::from_pixel(320, 180, Rgb([245, 242, 236]))
            .save(&ref_img)
            .unwrap();
        RgbImage::from_pixel(320, 180, Rgb([245, 242, 236]))
            .save(&bg_img)
            .unwrap();

        let prep = call_workflow_driver(
            &dir,
            json!({
                "op": "prepare",
                "workflow": "pptx_editable",
                "coordinator": "session:test-coord",
                "tool_prefix": "mcp__office__",
                "input": {
                    "mode": "agentic",
                    "pages": [{
                        "id": "P01",
                        "reference": "ref.png",
                        "background": "bg.png"
                    }],
                    "deliverable": "out/deck.pptx",
                    "instructions": "Keep exact title."
                }
            }),
        );
        assert_eq!(prep["isError"], false, "prepare failed: {prep}");
        let prep_val: Value =
            serde_json::from_str(prep["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(prep_val["status"], "ready");
        assert_eq!(prep_val["mode"], "agentic");
        assert_eq!(prep_val["items"], json!(["P01"]));

        let next = call_workflow_driver(
            &dir,
            json!({
                "op": "next",
                "workflow": "pptx_editable",
                "coordinator": "session:test-coord",
                "tool_prefix": "mcp__office__",
                "workflow_id": prep_val["workflow_id"]
            }),
        );
        assert_eq!(next["isError"], false, "next failed: {next}");
        let next_val: Value =
            serde_json::from_str(next["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(next_val["done"], false);
        assert_eq!(next_val["blocked"], false);
        let jobs = next_val["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["item"], "P01");
        assert_eq!(jobs[0]["phase"], "make");
        assert_eq!(jobs[0]["role"], "maker");
        assert!(
            jobs[0]["allowed_tools"]
                .as_array()
                .unwrap()
                .contains(&json!("mcp__office__pptx_tool"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pptx_workflow_driver_packed_mode_runs_full_make_reject_arbitrate_repair_accept_finalize() {
        let dir =
            std::env::temp_dir().join(format!("octos-office-wf-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        RgbImage::from_pixel(640, 360, Rgb([245, 242, 236]))
            .save(dir.join("ref.png"))
            .unwrap();
        RgbImage::from_pixel(640, 360, Rgb([245, 242, 236]))
            .save(dir.join("bg.png"))
            .unwrap();
        std::fs::write(
            dir.join("copy.json"),
            serde_json::to_vec(&json!({ "P01": { "title": "Hello Packed" } })).unwrap(),
        )
        .unwrap();

        let call_driver = |payload: Value| -> Value {
            let res = call_workflow_driver(&dir, payload);
            assert_eq!(res["isError"], false, "driver error: {res}");
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        // 1. Prepare (explicit packed mode)
        let prep = call_driver(json!({
            "op": "prepare",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "tool_prefix": "mcp__office__",
            "input": {
                "mode": "packed",
                "pages": [{
                    "id": "P01",
                    "reference": "ref.png",
                    "background": "bg.png",
                    "inputs": ["copy.json"]
                }],
                "deliverable": "out/deck.pptx",
                "instructions": "Keep exact title."
            }
        }));
        assert_eq!(prep["mode"], "packed");
        let wf_id = prep["workflow_id"].as_str().unwrap().to_string();

        // 2. Next -> packed single-turn Maker job
        let n1 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j1 = &n1["jobs"][0];
        assert_eq!(j1["phase"], "make");
        assert_eq!(j1["fresh_session"], true);
        assert_eq!(j1["allowed_tools"], json!([]));
        assert_eq!(j1["max_model_calls"], 2);
        assert_eq!(j1["attachments"].as_array().unwrap().len(), 2);
        let maker_out = j1["output_path"].as_str().unwrap();

        // Feed Maker JSON reply -> Next runs real DeckCraft cycle and advances to Review
        std::fs::write(
            dir.join(maker_out),
            serde_json::to_string(&json!({
                "styles": {
                    "title": { "font": "Noto Sans SC", "size_pt": 28, "color": "#1A1A1A", "bold": true }
                },
                "texts": [
                    { "id": "t1", "style": "title", "text": "Hello Packed", "box": [40, 40, 480, 70] }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let n2 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j2 = &n2["jobs"][0];
        assert_eq!(
            j2["phase"], "review",
            "expected review after cycle, got {n2}"
        );
        assert!(j2["attachments"].as_array().unwrap().len() >= 2);
        let rev1_out = j2["output_path"].as_str().unwrap();

        // 3. Feed Reviewer rejection (visible finding) -> Next routes to Arbitrate
        std::fs::write(
            dir.join(rev1_out),
            serde_json::to_string(&json!({
                "accepted": false,
                "score": 88,
                "component_scores": {
                    "content": 20, "editability": 20, "typography": 16,
                    "readability": 12, "fidelity": 10, "sources": 10
                },
                "critical_defects": [],
                "open_required_findings": [{
                    "id": "f-title-pos",
                    "kind": "visible",
                    "impact": "Title sits slightly too high",
                    "box": [40, 40, 480, 70],
                    "repair_intent": "Move title down slightly"
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let n3 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j3 = &n3["jobs"][0];
        assert_eq!(
            j3["phase"], "arbitrate",
            "expected arbitrate after visible rejection, got {n3}"
        );
        let arb_out = j3["output_path"].as_str().unwrap();

        // 4. Feed Arbiter confirm -> Next routes to Repair
        std::fs::write(
            dir.join(arb_out),
            serde_json::to_string(&json!({
                "decision": "confirm",
                "finding_observations": {
                    "f-title-pos": "Confirmed title sits too high against reference."
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let n4 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j4 = &n4["jobs"][0];
        assert_eq!(
            j4["phase"], "repair",
            "expected repair after arbiter confirm, got {n4}"
        );
        let rep_out = j4["output_path"].as_str().unwrap();

        // 5. Feed Delta-Patch Repaired Maker JSON -> Next merges onto prev spec, runs cycle, routes to Review
        std::fs::write(
            dir.join(rep_out),
            serde_json::to_string(&json!({
                "upsert": [
                    { "id": "t1", "box": [40, 60, 480, 70] }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let n5 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j5 = &n5["jobs"][0];
        assert_eq!(
            j5["phase"], "review",
            "expected re-review after repair, got {n5}"
        );
        let rev2_out = j5["output_path"].as_str().unwrap();

        // 6. Feed Reviewer acceptance -> Next returns done=true
        std::fs::write(
            dir.join(rev2_out),
            serde_json::to_string(&json!({
                "accepted": true,
                "score": 98,
                "component_scores": {
                    "content": 20, "editability": 20, "typography": 19,
                    "readability": 15, "fidelity": 14, "sources": 10
                },
                "critical_defects": [],
                "open_required_findings": [],
                "delivery_checks": {
                    "copy": { "status": "pass", "basis": "Exact title verified." },
                    "artwork": { "status": "pass", "basis": "Background unmodified." },
                    "readability": { "status": "pass", "basis": "Clear and unclipped." },
                    "editability": { "status": "pass", "basis": "Native text box verified." }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let n6 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(
            n6["done"], true,
            "expected done=true after acceptance, got {n6}"
        );

        // 7. Finalize -> assembles and renders deliverable PPTX
        let fin = call_driver(json!({
            "op": "finalize",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(fin["status"], "assembled");
        assert!(dir.join("out/deck.pptx").is_file());
        assert!(dir.join("out/deck-rendered/slide-001.png").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pptx_workflow_driver_direct_mode_builds_polishes_and_assembles_raw_image_slide() {
        let dir =
            std::env::temp_dir().join(format!("octos-office-wf-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        RgbImage::from_pixel(640, 360, Rgb([248, 246, 241]))
            .save(dir.join("raw.png"))
            .unwrap();

        let call_driver = |payload: Value| -> Value {
            let res = call_workflow_driver(&dir, payload);
            assert_eq!(res["isError"], false, "driver error: {res}");
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        // 1. Prepare default mode (= direct, 2 slides: 1 with artwork + 1 pure vector without artwork)
        let prep = call_driver(json!({
            "op": "prepare",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "input": {
                "pages": [
                    { "id": "P01", "reference": "raw.png" },
                    { "id": "P02", "reference": "raw.png" }
                ],
                "deliverable": "out/direct-deck.pptx",
                "instructions": "Raw image to editable PPTX."
            }
        }));
        assert_eq!(prep["mode"], "direct");
        let wf_id = prep["workflow_id"].as_str().unwrap().to_string();

        // 2. Turn 1: build jobs for both pages
        let n1 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n1["done"], false);
        assert_eq!(n1["jobs"].as_array().unwrap().len(), 2);
        let j1 = &n1["jobs"][0];
        let j1_p2 = &n1["jobs"][1];
        assert_eq!(j1["phase"], "build");
        assert_eq!(j1["role"], "author");
        let out1 = j1["output_path"].as_str().unwrap();
        let out1_p2 = j1_p2["output_path"].as_str().unwrap();

        // Write expressive Turn-1 reply for P01 (runs + custom Bézier path + roundRect + artwork)
        std::fs::write(
            dir.join(out1),
            serde_json::to_string(&json!({
                "texts": [{
                    "id": "t01",
                    "box": [40, 40, 500, 60],
                    "size_pt": 24,
                    "bold": true,
                    "runs": [
                        { "text": "AAIF", "color": "C49732" },
                        { "text": " vs ", "color": "1A1A1A" },
                        { "text": "OAOSF", "color": "C49732" }
                    ]
                }],
                "shapes": [
                    { "id": "card1", "preset": "roundRect", "box": [40, 120, 260, 180], "color": "FFFFFF", "border_color": "C49732", "border_pt": 1.5 },
                    { "id": "wire1", "box": [300, 180, 120, 40], "color": "none", "border_color": "C49732", "border_pt": 1.5, "path": "M 0 0 L 80 0 L 120 40", "tail_end": "triangle" }
                ],
                "artwork": [
                    { "id": "art1", "box": [430, 120, 160, 160], "source_crop": [430, 120, 160, 160], "basis": "right graphic" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        // Write pure-vector Turn-1 reply for P02 (ZERO artwork_layers -> tests null-key regression!)
        std::fs::write(
            dir.join(out1_p2),
            serde_json::to_string(&json!({
                "texts": [{
                    "id": "t01",
                    "text": "Pure Vector Table",
                    "box": [40, 40, 500, 60],
                    "size_pt": 24,
                    "bold": true
                }],
                "shapes": [
                    { "id": "hdr1", "preset": "rect", "box": [40, 120, 560, 48], "color": "C49732" }
                ],
                "artwork": []
            }))
            .unwrap(),
        )
        .unwrap();

        // 3. After Turn-1 build, BOTH pages route to independent visual Judge with [ref, render, diff, blank].
        let n2 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n2["done"], false);
        let jobs2 = n2["jobs"].as_array().unwrap();
        assert_eq!(jobs2.len(), 2);
        for j in jobs2 {
            assert_eq!(j["phase"], "judge");
            assert_eq!(j["role"], "judge");
            assert_eq!(j["attachments"].as_array().unwrap().len(), 4);
        }
        // Judge rejects P01 with a concrete defect and approves P02 immediately.
        std::fs::write(
            dir.join(jobs2[0]["output_path"].as_str().unwrap()),
            r#"{"pass":false,"score":74,"defects":["[40,120,260,180] card height too short"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(jobs2[1]["output_path"].as_str().unwrap()),
            r#"{"pass":true,"score":94,"defects":[]}"#,
        )
        .unwrap();

        // 4. P02 is done+approved; P01 routes to Repair with escalated effort (`low` -> `medium`) + diff overlay.
        let n3 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n3["done"], false);
        let jobs3 = n3["jobs"].as_array().unwrap();
        assert_eq!(jobs3.len(), 1);
        assert_eq!(jobs3[0]["item"], "P01");
        assert_eq!(jobs3[0]["phase"], "repair");
        assert_eq!(jobs3[0]["role"], "author");
        assert_eq!(jobs3[0]["effort"], "medium");
        assert_eq!(jobs3[0]["attachments"].as_array().unwrap().len(), 4);
        assert!(
            jobs3[0]["prompt"]
                .as_str()
                .unwrap()
                .contains("card height too short")
        );
        std::fs::write(
            dir.join(jobs3[0]["output_path"].as_str().unwrap()),
            r#"{"upsert_shapes":[{"id":"card1","box":[40,120,260,210]}]}"#,
        )
        .unwrap();

        // 5. Repaired P01 routes back to independent Judge for verification -> approves!
        let n4 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n4["done"], false);
        let jobs4 = n4["jobs"].as_array().unwrap();
        assert_eq!(jobs4.len(), 1);
        assert_eq!(jobs4[0]["item"], "P01");
        assert_eq!(jobs4[0]["phase"], "judge");
        std::fs::write(
            dir.join(jobs4[0]["output_path"].as_str().unwrap()),
            r#"{"pass":true,"score":96,"defects":[]}"#,
        )
        .unwrap();

        let n5 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n5["done"], true);

        // 6. Finalize -> pure-Rust DeckCraft multi-slide assembly with honest approval summary
        let fin = call_driver(json!({
            "op": "finalize",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(fin["status"], "assembled");
        assert_eq!(fin["mode"], "direct");
        assert_eq!(fin["slide_count"], 2);
        assert_eq!(fin["approved_slides"], 2);
        assert_eq!(fin["unapproved_slides"], json!([]));
        assert!(dir.join("out/direct-deck.pptx").is_file());
        assert!(dir.join("out/direct-deck-rendered/slide-001.png").is_file());
        assert!(dir.join("out/direct-deck-rendered/slide-002.png").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pptx_workflow_driver_restyle_preserves_text_and_speaker_notes() {
        let dir =
            std::env::temp_dir().join(format!("octos-office-wf-restyle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Build a 1-slide source PPTX with a title, body, and speaker notes via DeckCraft.
        RgbImage::from_pixel(640, 360, Rgb([250, 250, 250]))
            .save(dir.join("bg.png"))
            .unwrap();
        let src_spec = json!({
            "schema_version": 1,
            "canvas": { "width_px": 640, "height_px": 360, "width_in": 10, "height_in": 5.625 },
            "styles": { "h1": { "font": "Noto Sans SC", "size_pt": 24, "color": "111111", "bold": true } },
            "pages": [{
                "id": "S01",
                "background": "bg.png",
                "copy": { "t1": "Original Headline" },
                "notes": "Keep these exact speaker notes!",
                "texts": [{ "id": "t1", "text": "Original Headline", "style": "h1", "box": [40, 40, 400, 60] }]
            }]
        });
        std::fs::write(
            dir.join("src-spec.json"),
            serde_json::to_vec(&src_spec).unwrap(),
        )
        .unwrap();
        let built = crate::pptx_bridge::run_pptx_tool(
            &dir,
            json!({ "action": "build", "spec": "src-spec.json", "output": "src-build" }),
            Some("session:test-coord"),
        )
        .unwrap();
        assert_ne!(built["tool_success"], false);
        std::fs::copy(dir.join("src-build/editable.pptx"), dir.join("source.pptx")).unwrap();

        let call_driver = |payload: Value| -> Value {
            let res = call_workflow_driver(&dir, payload);
            assert_eq!(res["isError"], false, "driver error: {res}");
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        // 1. Prepare pptx_restyle in explicit legacy json mode
        let prep = call_driver(json!({
            "op": "prepare",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "input": {
                "mode": "json",
                "source": "source.pptx",
                "deliverable": "out/restyled.pptx",
                "instructions": "Restyle into warm KDN theme with gold header card."
            }
        }));
        assert_eq!(prep["workflow"], "pptx_restyle");
        assert_eq!(prep["mode"], "json");
        let wf_id = prep["workflow_id"].as_str().unwrap().to_string();

        // 2. Turn 1: build job
        let n1 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n1["done"], false);
        let j1 = &n1["jobs"][0];
        let out1 = j1["output_path"].as_str().unwrap();
        std::fs::write(
            dir.join(out1),
            serde_json::to_string(&json!({
                "canvas_color": "F8F6F1",
                "upsert_texts": [{
                    "shape_index": 1,
                    "box": [48, 36, 520, 64],
                    "size_pt": 28,
                    "color": "B8860B",
                    "bold": true
                }],
                "shapes": [{
                    "id": "bar1",
                    "preset": "rect",
                    "box": [32, 36, 8, 64],
                    "color": "B8860B",
                    "z": -5
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        // 3. Turn 2: independent visual judge approves the restyled slide + records harness_issue
        let n2 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n2["done"], false);
        assert_eq!(n2["jobs"][0]["role"], "judge");
        assert_eq!(n2["jobs"][0]["phase"], "judge");
        let out2 = n2["jobs"][0]["output_path"].as_str().unwrap();
        std::fs::write(
            dir.join(out2),
            r#"{"pass":true,"score":96,"defects":[],"harness_issue":"Noto Sans SC Bold slightly lighter than source display face"}"#,
        )
        .unwrap();

        let n3 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n3["done"], true);

        // 4. Finalize -> verify restyled deck, honest approval, harness_issues, text, and notes!
        let fin = call_driver(json!({
            "op": "finalize",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(fin["status"], "assembled");
        assert_eq!(fin["approved_slides"], 1);
        assert_eq!(fin["unapproved_slides"], json!([]));
        assert_eq!(fin["harness_issues"].as_array().unwrap().len(), 1);
        assert_eq!(fin["preserved_text_boxes"], 1);
        assert_eq!(fin["preserved_notes_slides"], 1);
        assert_eq!(fin["verification"]["status"], "verified");
        assert!(dir.join("out/restyled.pptx").is_file());
        assert!(dir.join("out/restyled-blank.pptx").is_file());
        assert!(dir.join("out/restyled-rendered/slide-001.png").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pptx_workflow_driver_restyle_default_code_mode_compiles_rust_audits_and_verifies() {
        let dir = std::env::temp_dir().join(format!(
            "octos-office-wf-restyle-code-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        RgbImage::from_pixel(640, 360, Rgb([250, 250, 250]))
            .save(dir.join("bg.png"))
            .unwrap();
        let src_spec = json!({
            "schema_version": 1,
            "canvas": { "width_px": 640, "height_px": 360, "width_in": 10, "height_in": 5.625 },
            "styles": { "h1": { "font": "Noto Sans SC", "size_pt": 24, "color": "111111", "bold": true } },
            "pages": [{
                "id": "S01",
                "background": "bg.png",
                "copy": { "t1": "Code-Driven Pure Rust Headline" },
                "notes": "Speaker notes survive pure-Rust code-driven restyle!",
                "texts": [{ "id": "t1", "text": "Code-Driven Pure Rust Headline", "style": "h1", "box": [40, 40, 460, 60] }]
            }]
        });
        std::fs::write(
            dir.join("src-spec.json"),
            serde_json::to_vec(&src_spec).unwrap(),
        )
        .unwrap();
        let built = crate::pptx_bridge::run_pptx_tool(
            &dir,
            json!({ "action": "build", "spec": "src-spec.json", "output": "src-build" }),
            Some("session:test-coord"),
        )
        .unwrap();
        assert_ne!(built["tool_success"], false);
        std::fs::copy(dir.join("src-build/editable.pptx"), dir.join("source.pptx")).unwrap();

        let call_driver = |payload: Value| -> Value {
            let res = call_workflow_driver(&dir, payload);
            assert_eq!(res["isError"], false, "driver error: {res}");
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        // 1. Default mode for pptx_restyle is now pure-Rust `code` mode.
        let prep = call_driver(json!({
            "op": "prepare",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "input": {
                "source": "source.pptx",
                "deliverable": "out/restyled-code.pptx",
                "instructions": "Clean warm Morandi theme."
            }
        }));
        assert_eq!(prep["workflow"], "pptx_restyle");
        assert_eq!(prep["mode"], "code");
        let wf_id = prep["workflow_id"].as_str().unwrap().to_string();

        // 2. Build turn emits a pure-Rust code prompt referencing `restyle_sdk.rs`.
        let n1 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j1 = &n1["jobs"][0];
        assert_eq!(j1["phase"], "build");
        assert!(j1["prompt"].as_str().unwrap().contains("restyle_sdk.rs"));
        let out1 = j1["output_path"].as_str().unwrap();

        // Feed real Edition 2024 Rust code using `restyle_sdk.rs`.
        let rust_reply = r##"```rust
include!("restyle_sdk.rs");

fn main() {
    let shapes = vec![
        rect("accent", 24.0, 32.0, 8.0, 56.0).fill(CLAY).z(-5),
        hline(2, 24.0, 680.0, 102.0, RULE, 0.75),
    ];
    let texts = vec![
        txt(1, 44.0, 32.0, 620.0, 56.0).size(26.0).color(INK).bold(true),
    ];
    emit_slide_spec(1, "#F5F2EE", &shapes, &texts);
}
```"##;
        std::fs::write(dir.join(out1), rust_reply).unwrap();

        // 3. Driver compiles & runs the Rust code via `rustc`, renders, audits, and routes to Judge.
        let n2 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n2["done"], false);
        assert_eq!(n2["jobs"][0]["role"], "judge", "expected judge turn: {n2}");
        let out2 = n2["jobs"][0]["output_path"].as_str().unwrap();
        std::fs::write(dir.join(out2), r#"{"pass":true,"score":97,"defects":[]}"#).unwrap();

        let n3 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n3["done"], true);

        // 4. Finalize verifies verbatim text + notes via pure-Rust `verify_restyle`.
        let fin = call_driver(json!({
            "op": "finalize",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(fin["status"], "assembled");
        assert_eq!(fin["approved_slides"], 1);
        assert_eq!(fin["preserved_text_boxes"], 1);
        assert_eq!(fin["preserved_notes_slides"], 1);
        assert_eq!(fin["native_shapes"], 2);
        assert_eq!(fin["verification"]["status"], "verified");
        assert_eq!(fin["verification"]["matched_text_slides"], 1);
        assert_eq!(fin["verification"]["matched_notes_slides"], 1);
        assert!(dir.join("out/restyled-code.pptx").is_file());
        assert_eq!(fin["gallery"], "out/restyled-code-gallery.jpg");
        assert!(dir.join("out/restyled-code-gallery.jpg").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pptx_restyle_route2_plan_text_only_author_and_blind_judge_flow() {
        let dir = std::env::temp_dir().join(format!(
            "octos-office-wf-restyle-route2-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("inputs")).unwrap();

        // Build a 1-slide source deck with speaker notes.
        RgbImage::from_pixel(640, 360, Rgb([250, 250, 250]))
            .save(dir.join("inputs/src-bg.png"))
            .unwrap();
        let src_spec = json!({
            "schema_version": 1,
            "canvas": { "width_px": 640, "height_px": 360, "width_in": 10, "height_in": 5.625 },
            "styles": { "h1": { "font": "Noto Sans SC", "size_pt": 24, "color": "222222", "bold": true } },
            "pages": [{
                "id": "S01",
                "background": "src-bg.png",
                "copy": { "t1": "Enterprise Agentic Compute" },
                "notes": "Route 2 verbatim speaker notes.",
                "texts": [{ "id": "t1", "text": "Enterprise Agentic Compute", "style": "h1", "box": [40, 30, 560, 48] }]
            }]
        });
        std::fs::write(
            dir.join("inputs/src-spec.json"),
            serde_json::to_vec(&src_spec).unwrap(),
        )
        .unwrap();
        let src_build = pptx_bridge::run_pptx_tool(
            &dir,
            json!({
                "action": "build",
                "spec": "inputs/src-spec.json",
                "output": "inputs/src-build"
            }),
            Some("session:test-coord"),
        )
        .unwrap();
        assert_ne!(src_build["tool_success"], false, "{src_build}");
        std::fs::copy(
            dir.join("inputs/src-build/editable.pptx"),
            dir.join("inputs/source.pptx"),
        )
        .unwrap();

        // Stage-1 concept design image and Stage-2 clean blank plate with one dark icon cluster.
        RgbImage::from_pixel(640, 360, Rgb([242, 240, 237]))
            .save(dir.join("inputs/design-01.jpg"))
            .unwrap();
        let mut blank = RgbImage::from_pixel(640, 360, Rgb([242, 240, 237]));
        for y in 160..220 {
            for x in 480..540 {
                blank.put_pixel(x, y, Rgb([55, 48, 45]));
            }
        }
        blank.save(dir.join("inputs/blank-01.jpg")).unwrap();

        let call_driver = |payload: Value| -> Value {
            let res = call_workflow_driver(&dir, payload);
            assert_eq!(res["isError"], false, "driver error: {res}");
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        let prep = call_driver(json!({
            "op": "prepare",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "input": {
                "source": "inputs/source.pptx",
                "deliverable": "out/route2.pptx",
                "author_text_only": true,
                "blind_judge": true,
                "min_score": 90,
                "pages": [{
                    "slide_index": 1,
                    "design": "inputs/design-01.jpg",
                    "background": "inputs/blank-01.jpg"
                }]
            }
        }));
        assert_eq!(prep["author_text_only"], true);
        assert_eq!(prep["blind_judge"], true);
        let wf_id = prep["workflow_id"].as_str().unwrap().to_string();

        // 1. Visual Plan turn runs first because author_text_only=true and layout_notes was omitted.
        let n1 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j1 = &n1["jobs"][0];
        assert_eq!(j1["phase"], "plan");
        assert_eq!(j1["role"], "judge");
        assert_eq!(j1["max_model_calls"], 2);
        assert_eq!(j1["max_output_tokens"], 8192);
        assert_eq!(j1["attachments"].as_array().unwrap().len(), 2);
        std::fs::write(
            dir.join(j1["output_path"].as_str().unwrap()),
            r#"{"cluster_labels":["Server rack illustration"],"layout_notes":"Left masthead at x=24..560, keep right icon at x=720..810 uncovered."}"#,
        )
        .unwrap();

        // 2. Author Build turn receives ZERO image attachments + labeled cluster + layout blueprint.
        let n2 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j2 = &n2["jobs"][0];
        assert_eq!(j2["phase"], "build");
        assert_eq!(j2["role"], "author");
        assert!(
            j2["attachments"].as_array().unwrap().is_empty(),
            "author_text_only build must attach zero images: {j2}"
        );
        let p2 = j2["prompt"].as_str().unwrap();
        assert!(p2.contains("Server rack illustration"));
        assert!(p2.contains("Left masthead at x=24..560"));
        let rust_reply = r##"```rust
include!("restyle_sdk.rs");

fn main() {
    let shapes = vec![
        hline("rule1", 24.0, 560.0, 92.0, RULE, 0.75),
        dot("d1", 40.0, 140.0, 4.5, SLATE),
        ring("r1", 56.0, 140.0, 4.5, RULE, 0.9),
    ];
    let texts = vec![
        txt(1, 24.0, 32.0, 540.0, 48.0).size(24.0).color(INK).bold(true).anchor("middle"),
    ];
    emit_slide_spec(1, "inputs/blank-01.jpg", &shapes, &texts);
}
```"##;
        std::fs::write(dir.join(j2["output_path"].as_str().unwrap()), rust_reply).unwrap();

        // 3. Blind Judge inspects original source + blank plate + render + anti-cheat, NEVER Stage-1 design/compare/diff.
        let n3 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        let j3 = &n3["jobs"][0];
        assert_eq!(j3["phase"], "judge");
        assert_eq!(j3["role"], "judge");
        assert_eq!(j3["max_model_calls"], 2);
        assert_eq!(j3["max_output_tokens"], 16384);
        let judge_atts: Vec<&str> = j3["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            judge_atts
                .iter()
                .any(|a| a.contains("source-rendered/slide-001.png")),
            "blind judge must inspect original source slide: {judge_atts:?}"
        );
        assert!(
            !judge_atts
                .iter()
                .any(|a| a.contains("compare-") || a.contains("diff-") || a.contains("ref-ruler")),
            "blind judge must NOT see Stage-1 design/compare/diff: {judge_atts:?}"
        );
        assert!(
            j3["prompt"]
                .as_str()
                .unwrap()
                .contains("Enterprise Agentic Compute")
        );
        std::fs::write(
            dir.join(j3["output_path"].as_str().unwrap()),
            r#"{"pass":true,"score":93,"defects":[]}"#,
        )
        .unwrap();

        let n4 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(n4["done"], true);

        let fin = call_driver(json!({
            "op": "finalize",
            "workflow": "pptx_restyle",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id
        }));
        assert_eq!(fin["status"], "assembled");
        assert_eq!(fin["verification"]["status"], "verified");
        assert_eq!(fin["gallery"], "out/route2-gallery.jpg");
        assert!(dir.join("out/route2-gallery.jpg").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pptx_direct_next_honors_limit_exclude_items_and_temperature() {
        let dir =
            std::env::temp_dir().join(format!("octos-office-wf-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        for name in ["p1.png", "p2.png", "p3.png"] {
            RgbImage::from_pixel(640, 360, Rgb([248, 246, 241]))
                .save(dir.join(name))
                .unwrap();
        }
        let call_driver = |payload: Value| -> Value {
            let res = call_workflow_driver(&dir, payload);
            assert_eq!(res["isError"], false, "driver error: {res}");
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        let prep = call_driver(json!({
            "op": "prepare",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "input": {
                "deliverable": "out/batched.pptx",
                "pages": [
                    { "id": "P01", "reference": "p1.png" },
                    { "id": "P02", "reference": "p2.png" },
                    { "id": "P03", "reference": "p3.png" }
                ]
            }
        }));
        let wf_id = prep["workflow_id"].as_str().unwrap();

        // Batch 1: limit=1 returns only P01 with default temperature=0.6 and max_output_tokens=16384.
        let b1 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id,
            "limit": 1
        }));
        assert_eq!(b1["done"], false);
        assert_eq!(b1["blocked"], false);
        assert_eq!(b1["has_more"], true);
        let jobs1 = b1["jobs"].as_array().unwrap();
        assert_eq!(jobs1.len(), 1);
        assert_eq!(jobs1[0]["item"], "P01");
        assert_eq!(jobs1[0]["temperature"], 0.6);
        assert_eq!(jobs1[0]["max_output_tokens"], 16384);

        // Batch 2: exclude P01 with limit=2 returns P02 and P03.
        let b2 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id,
            "limit": 2,
            "exclude_items": ["P01"]
        }));
        assert_eq!(b2["blocked"], false);
        assert_eq!(b2["has_more"], false);
        let items2: Vec<&str> = b2["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["item"].as_str().unwrap())
            .collect();
        assert_eq!(items2, vec!["P02", "P03"]);

        // Batch 3: all 3 excluded while in-flight -> jobs empty, blocked=false.
        let b3 = call_driver(json!({
            "op": "next",
            "workflow": "pptx_editable",
            "coordinator": "session:test-coord",
            "workflow_id": wf_id,
            "limit": 1,
            "exclude_items": ["P01", "P02", "P03"]
        }));
        assert_eq!(b3["done"], false);
        assert_eq!(b3["blocked"], false);
        assert_eq!(b3["jobs"].as_array().unwrap().len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
