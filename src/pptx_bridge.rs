//! In-process bridge to `octos-pptx` (DeckCraft engine, native PNG renderer, Apple Vision OCR).
//!
//! Runs every `pptx_tool` invocation on a 16 MiB-stack worker thread with panic isolation,
//! reads host-injected role identity from `OCTOS_AGENT_IDENTITY` / `OCTOS_CONTINUATION_OWNER`,
//! and converts `model_media` workspace image paths into MCP `Content::Image` blocks.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use eyre::{Result, bail, eyre};
use serde_json::{Value, json};

const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const MAX_MCP_IMAGES: usize = 4;
const MAX_MCP_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
const MANIFEST_JSON: &str = include_str!("../crates/pptx-runtime/manifest.json");

/// Return the MCP tool definition for `pptx_tool`, synced directly from `pptx-runtime/manifest.json`.
pub fn pptx_tool_definition() -> Value {
    let manifest: Value =
        serde_json::from_str(MANIFEST_JSON).expect("embedded pptx-runtime manifest.json is valid");
    let tool = &manifest["tools"][0];
    json!({
        "name": "pptx_tool",
        "description": tool["description"],
        "inputSchema": tool["input_schema"]
    })
}

/// Resolve caller identity from an explicit override or host-injected environment variables.
pub fn host_identity(override_owner: Option<&str>) -> Option<String> {
    if let Some(owner) = override_owner.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(owner.to_string());
    }
    std::env::var("OCTOS_AGENT_IDENTITY")
        .ok()
        .or_else(|| std::env::var("OCTOS_CONTINUATION_OWNER").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Execute one `pptx_tool` JSON request on a 16 MiB-stack worker thread with panic isolation.
pub fn run_pptx_tool(
    workspace: &Path,
    request: Value,
    owner_override: Option<&str>,
) -> Result<Value> {
    let root = workspace.to_path_buf();
    let owner = host_identity(owner_override);
    let receipts_dir = std::env::var_os("OCTOS_WORKFLOW_RECEIPTS_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let handle = std::thread::Builder::new()
        .name("octos-pptx-worker".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let mut ctx = octos_pptx::Context::new(&root)?;
                ctx.continuation_owner = owner;
                ctx.workflow_receipts_dir = receipts_dir;
                ctx.execute_top_level(request)
            }))
        })
        .map_err(|e| eyre!("could not start PPTX worker thread: {e}"))?;

    match handle.join() {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(err))) => Err(eyre!("{err:#}")),
        Ok(Err(panic_payload)) => {
            let msg = panic_payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic_payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            bail!("PPTX worker panicked: {msg}");
        }
        Err(_) => bail!("PPTX worker thread terminated unexpectedly"),
    }
}

/// Execute `pptx_tool` and format the result as an MCP `tools/call` payload, attaching any
/// workspace-confined `model_media` previews directly as MCP `image` content blocks.
pub fn pptx_mcp_result(workspace: &Path, request: Value) -> Value {
    match run_pptx_tool(workspace, request, None) {
        Ok(value) => {
            let is_error = value["tool_success"] == false;
            let text = serde_json::to_string(&value).unwrap_or_default();
            let mut content = vec![json!({ "type": "text", "text": text })];

            if let Ok(canon_root) = workspace.canonicalize()
                && let Some(items) = value.get("model_media").and_then(Value::as_array)
            {
                let mut attached = 0usize;
                for item in items {
                    if attached >= MAX_MCP_IMAGES {
                        break;
                    }
                    let Some(raw_path) = item
                        .as_str()
                        .or_else(|| item.get("path").and_then(Value::as_str))
                    else {
                        continue;
                    };
                    if let Some((mime, b64)) = load_confined_image(&canon_root, raw_path) {
                        content.push(json!({
                            "type": "image",
                            "data": b64,
                            "mimeType": mime
                        }));
                        attached += 1;
                    }
                }
            }

            json!({
                "content": content,
                "isError": is_error
            })
        }
        Err(err) => json!({
            "content": [{ "type": "text", "text": format!("{err:#}") }],
            "isError": true
        }),
    }
}

fn load_confined_image(canon_root: &Path, raw_path: &str) -> Option<(&'static str, String)> {
    let candidate = Path::new(raw_path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canon_root.join(candidate)
    };
    let canonical = joined.canonicalize().ok()?;
    if !canonical.starts_with(canon_root) {
        return None;
    }
    let meta = std::fs::metadata(&canonical).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MCP_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&canonical).ok()?;
    let mime = detect_image_mime(&bytes)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some((mime, b64))
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

/// CLI stdin/stdout JSON mode matching legacy `octos-pptx pptx_tool < request.json`.
pub fn run_pptx_cli(workspace: &Path) -> Result<i32> {
    let mut input = String::new();
    std::io::stdin()
        .take(16 * 1024 * 1024 + 1)
        .read_to_string(&mut input)?;
    if input.len() > 16 * 1024 * 1024 {
        bail!("request exceeds 16 MiB");
    }
    let request: Value = if input.trim().is_empty() {
        json!({ "action": "help" })
    } else {
        serde_json::from_str(&input)?
    };
    let (code, payload) = match run_pptx_tool(workspace, request, None) {
        Ok(value) if value["tool_success"] == false => (
            1,
            json!({
                "success": false,
                "output": serde_json::to_string(&value).unwrap_or_default(),
                "result": value
            }),
        ),
        Ok(value) if value["qa_command"] == true && value["status"] != "pass" => (
            2,
            json!({
                "success": value["tool_success"] != false,
                "model_media": value["model_media"].as_array().cloned().unwrap_or_default(),
                "output": serde_json::to_string(&value).unwrap_or_default(),
                "result": value
            }),
        ),
        Ok(value) => (
            0,
            json!({
                "success": value["tool_success"] != false,
                "model_media": value["model_media"].as_array().cloned().unwrap_or_default(),
                "output": serde_json::to_string(&value).unwrap_or_default(),
                "result": value
            }),
        ),
        Err(e) => (
            1,
            json!({
                "success": false,
                "output": format!("{e:#}")
            }),
        ),
    };
    writeln!(std::io::stdout(), "{payload}")?;
    Ok(code)
}

/// Serve `deckcraft-mcp` over stdio on a 16 MiB-stack worker thread.
pub fn run_deckcraft_mcp(workspace: &Path) -> Result<()> {
    let root = workspace.to_path_buf();
    let handle = std::thread::Builder::new()
        .name("deckcraft-mcp-worker".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || octos_pptx::serve_deckcraft_mcp(&root))
        .map_err(|e| eyre!("could not start deckcraft-mcp worker: {e}"))?;
    match handle.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(eyre!("{e:#}")),
        Err(_) => bail!("deckcraft-mcp worker thread panicked"),
    }
}
