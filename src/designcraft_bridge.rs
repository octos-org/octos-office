//! In-process bridge to `octos-designcraft` (DesignCraft headless editorial engine,
//! PDF/X-4 + IDML exporter, `vello_cpu` renderer, and pure-Rust contact-sheet/crop inspector).
//!
//! Runs every `designcraft_tool` invocation on a 16 MiB-stack worker thread with panic isolation
//! and converts workspace-confined `model_media` previews into MCP `Content::Image` blocks.

use std::io::{Read, Write};
use std::path::Path;

use base64::Engine as _;
use eyre::{Result, bail, eyre};
use serde_json::{Value, json};

const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const MAX_MCP_IMAGES: usize = 4;
const MAX_MCP_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
const MANIFEST_JSON: &str = include_str!("../crates/designcraft-runtime/manifest.json");

/// Return the MCP tool definition for `designcraft_tool`.
pub fn designcraft_tool_definition() -> Value {
    let manifest: Value = serde_json::from_str(MANIFEST_JSON)
        .expect("embedded designcraft-runtime manifest.json is valid");
    let tool = &manifest["tools"][0];
    json!({
        "name": "designcraft_tool",
        "description": tool["description"],
        "inputSchema": tool["input_schema"]
    })
}

/// Execute one `designcraft_tool` JSON request on a 16 MiB-stack worker thread with panic isolation.
pub fn run_designcraft_tool(workspace: &Path, request: Value) -> Result<Value> {
    let root = workspace.to_path_buf();
    let handle = std::thread::Builder::new()
        .name("octos-designcraft-worker".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let mut ctx = octos_designcraft::Context::new(&root)?;
                ctx.execute_top_level(request)
            }))
        })
        .map_err(|e| eyre!("could not start DesignCraft worker thread: {e}"))?;

    match handle.join() {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(err))) => Err(eyre!("{err:#}")),
        Ok(Err(panic_payload)) => {
            let msg = panic_payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic_payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            bail!("DesignCraft worker panicked: {msg}");
        }
        Err(_) => bail!("DesignCraft worker thread terminated unexpectedly"),
    }
}

/// Execute `designcraft_tool` and format the result as an MCP `tools/call` payload, attaching any
/// workspace-confined `model_media` previews directly as MCP `image` content blocks.
pub fn designcraft_mcp_result(workspace: &Path, request: Value) -> Value {
    match run_designcraft_tool(workspace, request) {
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
    } else {
        None
    }
}

/// CLI stdin/stdout JSON mode (`octos-office designcraft-tool < request.json`).
pub fn run_designcraft_cli(workspace: &Path) -> Result<i32> {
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
    let (code, payload) = match run_designcraft_tool(workspace, request) {
        Ok(value) if value["tool_success"] == false => (
            1,
            json!({
                "success": false,
                "output": serde_json::to_string(&value).unwrap_or_default(),
                "result": value
            }),
        ),
        Ok(value) => (
            0,
            json!({
                "success": true,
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
