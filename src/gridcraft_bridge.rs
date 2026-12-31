//! In-process bridge to `octos-gridcraft` (GridCraft headless pure-Rust spreadsheet engine).
//!
//! Runs every `gridcraft_tool` invocation on a 16 MiB-stack worker thread with panic isolation.

use std::io::{Read, Write};
use std::path::Path;

use eyre::{Result, bail, eyre};
use serde_json::{Value, json};

const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const MANIFEST_JSON: &str = include_str!("../crates/gridcraft-runtime/manifest.json");

/// Return the MCP tool definition for `gridcraft_tool`.
pub fn gridcraft_tool_definition() -> Value {
    let manifest: Value = serde_json::from_str(MANIFEST_JSON)
        .expect("embedded gridcraft-runtime manifest.json is valid");
    let tool = &manifest["tools"][0];
    json!({
        "name": "gridcraft_tool",
        "description": tool["description"],
        "inputSchema": tool["input_schema"]
    })
}

/// Execute one `gridcraft_tool` JSON request on a 16 MiB-stack worker thread with panic isolation.
pub fn run_gridcraft_tool(workspace: &Path, request: Value) -> Result<Value> {
    let root = workspace.to_path_buf();
    let handle = std::thread::Builder::new()
        .name("octos-gridcraft-worker".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let mut ctx = octos_gridcraft::Context::new(&root)?;
                ctx.execute_top_level(request)
            }))
        })
        .map_err(|e| eyre!("could not start GridCraft worker thread: {e}"))?;

    match handle.join() {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(err))) => Err(eyre!("{err:#}")),
        Ok(Err(panic_payload)) => {
            let msg = panic_payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic_payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            bail!("GridCraft worker panicked: {msg}");
        }
        Err(_) => bail!("GridCraft worker thread terminated unexpectedly"),
    }
}

/// Execute `gridcraft_tool` and format the result as an MCP `tools/call` payload.
pub fn gridcraft_mcp_result(workspace: &Path, request: Value) -> Value {
    match run_gridcraft_tool(workspace, request) {
        Ok(value) => {
            let is_error = value["tool_success"] == false;
            let text = serde_json::to_string(&value).unwrap_or_default();
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": is_error
            })
        }
        Err(err) => json!({
            "content": [{ "type": "text", "text": format!("{err:#}") }],
            "isError": true
        }),
    }
}

/// CLI stdin/stdout JSON mode (`octos-office gridcraft-tool < request.json`).
pub fn run_gridcraft_cli(workspace: &Path) -> Result<i32> {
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
    let (code, payload) = match run_gridcraft_tool(workspace, request) {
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
