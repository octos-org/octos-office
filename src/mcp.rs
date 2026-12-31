use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use eyre::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{error, info};

use crate::{
    designcraft_bridge, docx, gridcraft_bridge, pdfcraft_bridge, pptx, pptx_bridge, read,
    wordcraft_bridge, workflow, xlsx,
};

const PROTOCOL_VERSION: &str = "2025-03-26";

pub struct McpServer {
    workspace: PathBuf,
}

#[derive(Deserialize)]
struct ExtractArgs {
    path: String,
}

#[derive(Deserialize)]
struct UnpackArgs {
    path: String,
    output_dir: String,
}

#[derive(Deserialize)]
struct PackArgs {
    input_dir: String,
    output: String,
}

impl McpServer {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }

    pub fn tool_definitions() -> Value {
        json!([
            {
                "name": "office_create_docx",
                "description": "Generate a .docx Word document with title, paragraphs, tables, and optional embedded images.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "output": { "type": "string", "description": "Output relative .docx path inside workspace" },
                        "title": { "type": "string", "description": "Document title" },
                        "paragraphs": { "type": "array", "items": { "type": "string" } },
                        "tables": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "rows": { "type": "array", "items": { "type": "array", "items": { "type": "string" } } }
                                },
                                "required": ["rows"]
                            }
                        },
                        "images": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string" },
                                    "width_inches": { "type": "number" }
                                },
                                "required": ["path"]
                            }
                        }
                    },
                    "required": ["output", "title"]
                }
            },
            {
                "name": "office_create_xlsx",
                "description": "Generate an .xlsx Excel workbook with sheets, typed values, formulas, and cell styles.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "output": { "type": "string", "description": "Output relative .xlsx path inside workspace" },
                        "sheets": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "rows": { "type": "array", "items": { "type": "array" } }
                                },
                                "required": ["name", "rows"]
                            }
                        }
                    },
                    "required": ["output", "sheets"]
                }
            },
            {
                "name": "office_create_pptx",
                "description": "Generate a 16:9 .pptx presentation with editable titles, bullet points, and optional PNG/JPEG images.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "output": { "type": "string", "description": "Output relative .pptx path inside workspace" },
                        "slides": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": { "type": "string" },
                                    "bullets": { "type": "array", "items": { "type": "string" } },
                                    "image": {
                                        "type": "object",
                                        "properties": {
                                            "path": { "type": "string" },
                                            "width_inches": { "type": "number" }
                                        },
                                        "required": ["path"]
                                    }
                                },
                                "required": ["title"]
                            }
                        }
                    },
                    "required": ["output", "slides"]
                }
            },
            {
                "name": "office_extract",
                "description": "Extract readable text from an existing .docx, .xlsx, or .pptx file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path to .docx, .xlsx, or .pptx file" }
                    },
                    "required": ["path"]
                }
            },
            {
                "name": "office_unpack",
                "description": "Unpack an OOXML archive (.docx/.xlsx/.pptx) safely into a directory.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "output_dir": { "type": "string" }
                    },
                    "required": ["path", "output_dir"]
                }
            },
            {
                "name": "office_pack",
                "description": "Pack an unpacked OOXML directory back into a .docx/.xlsx/.pptx file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "input_dir": { "type": "string" },
                        "output": { "type": "string" }
                    },
                    "required": ["input_dir", "output"]
                }
            },
            pptx_bridge::pptx_tool_definition(),
            designcraft_bridge::designcraft_tool_definition(),
            gridcraft_bridge::gridcraft_tool_definition(),
            wordcraft_bridge::wordcraft_tool_definition(),
            pdfcraft_bridge::pdfcraft_tool_definition(),
            workflow::workflow_driver_definition()
        ])
    }

    pub async fn handle_message(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }
        let id = id.unwrap();

        match method {
            "initialize" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "octos-office",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })),
            "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": Self::tool_definitions() }
            })),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let workspace = self.workspace.clone();
                let result =
                    tokio::task::spawn_blocking(move || call_tool_sync(&workspace, &name, args))
                        .await
                        .unwrap_or_else(|e| error_result(format!("tool worker join error: {e}")));
                Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
            _ => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            })),
        }
    }

    fn resolve_path(workspace: &Path, raw: &str) -> PathBuf {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            workspace.join(p)
        }
    }
}

fn call_tool_sync(workspace: &Path, name: &str, args: Value) -> Value {
    match name {
        "office_create_docx" => match serde_json::from_value::<docx::DocxInput>(args) {
            Ok(input) => text_result(
                docx::generate(input, workspace).map(|p| format!("Created DOCX: {}", p.display())),
            ),
            Err(e) => error_result(format!("invalid office_create_docx arguments: {e}")),
        },
        "office_create_xlsx" => match serde_json::from_value::<xlsx::XlsxInput>(args) {
            Ok(input) => text_result(
                xlsx::generate(input, workspace).map(|p| format!("Created XLSX: {}", p.display())),
            ),
            Err(e) => error_result(format!("invalid office_create_xlsx arguments: {e}")),
        },
        "office_create_pptx" => match serde_json::from_value::<pptx::PptxInput>(args) {
            Ok(input) => text_result(
                pptx::generate(input, workspace).map(|p| format!("Created PPTX: {}", p.display())),
            ),
            Err(e) => error_result(format!("invalid office_create_pptx arguments: {e}")),
        },
        "office_extract" => match serde_json::from_value::<ExtractArgs>(args) {
            Ok(a) => text_result(read::extract_text(&McpServer::resolve_path(
                workspace, &a.path,
            ))),
            Err(e) => error_result(format!("invalid office_extract arguments: {e}")),
        },
        "office_unpack" => match serde_json::from_value::<UnpackArgs>(args) {
            Ok(a) => text_result(
                read::unpack_ooxml(
                    &McpServer::resolve_path(workspace, &a.path),
                    &McpServer::resolve_path(workspace, &a.output_dir),
                )
                .map(|n| format!("Unpacked {n} files into {}", a.output_dir)),
            ),
            Err(e) => error_result(format!("invalid office_unpack arguments: {e}")),
        },
        "office_pack" => match serde_json::from_value::<PackArgs>(args) {
            Ok(a) => text_result(
                read::pack_ooxml(
                    &McpServer::resolve_path(workspace, &a.input_dir),
                    &McpServer::resolve_path(workspace, &a.output),
                )
                .map(|n| format!("Packed {n} files into {}", a.output)),
            ),
            Err(e) => error_result(format!("invalid office_pack arguments: {e}")),
        },
        "pptx_tool" => pptx_bridge::pptx_mcp_result(workspace, args),
        "designcraft_tool" => designcraft_bridge::designcraft_mcp_result(workspace, args),
        "gridcraft_tool" => gridcraft_bridge::gridcraft_mcp_result(workspace, args),
        "wordcraft_tool" => wordcraft_bridge::wordcraft_mcp_result(workspace, args),
        "pdfcraft_tool" => pdfcraft_bridge::pdfcraft_mcp_result(workspace, args),
        "workflow_driver" => workflow::call_workflow_driver(workspace, args),
        other => error_result(format!("unknown tool: {other}")),
    }
}

fn text_result(res: Result<String>) -> Value {
    match res {
        Ok(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
        Err(e) => error_result(e.to_string()),
    }
}

fn error_result(msg: String) -> Value {
    json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
}

pub async fn serve_stdio(server: Arc<McpServer>) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                stdout.write_all(err.to_string().as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
                continue;
            }
        };
        if let Some(resp) = server.handle_message(msg).await {
            stdout.write_all(resp.to_string().as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

pub async fn serve_http(server: Arc<McpServer>, bind: &str) -> Result<()> {
    let app = Router::new()
        .route("/mcp", post(http_mcp))
        .route("/health", get(|| async { "ok" }))
        .with_state(server);

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(bind = %bind, "octos-office HTTP MCP server listening on POST /mcp");
    if let Err(e) = axum::serve(listener, app).await {
        error!(error = %e, "HTTP MCP server exited");
    }
    Ok(())
}

async fn http_mcp(
    State(server): State<Arc<McpServer>>,
    Json(msg): Json<Value>,
) -> (StatusCode, Json<Value>) {
    match server.handle_message(msg).await {
        Some(resp) => (StatusCode::OK, Json(resp)),
        None => (StatusCode::ACCEPTED, Json(json!({}))),
    }
}
