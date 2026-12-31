mod designcraft_bridge;
mod docx;
mod fonts;
mod gridcraft_bridge;
mod mcp;
mod ooxml;
mod pdfcraft_bridge;
mod pptx;
mod pptx_bridge;
mod pptx_direct;
mod pptx_packed;
mod pptx_restyle;
mod read;
mod wordcraft_bridge;
mod workflow;
mod xlsx;

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use eyre::Result;
use serde::Deserialize;

#[derive(Parser)]
#[command(
    name = "octos-office",
    version,
    about = "Standalone pure-Rust StoryTold Office CLI and MCP server for Octos (GridCraft XLSX, WordCraft DOCX, PdfCraft PDF, DeckCraft PPTX, DesignCraft Editorial)"
)]
struct Cli {
    /// Workspace root directory for generated files
    #[arg(long, env = "OCTOS_SESSION_WORKSPACE", global = true)]
    workspace: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run as an MCP server (stdio by default, or --http <addr>)
    Mcp {
        #[arg(long, env = "OCTOS_OFFICE_HTTP")]
        http: Option<String>,
    },
    /// Generate a DOCX, XLSX, or PPTX document from a JSON specification file
    Create { spec: PathBuf },
    /// Extract readable text from a .docx, .xlsx, or .pptx file
    Extract { file: PathBuf },
    /// Safely unpack an OOXML archive into a directory
    Unpack { file: PathBuf, output_dir: PathBuf },
    /// Pack an unpacked OOXML directory into a .docx/.xlsx/.pptx file
    Pack { input_dir: PathBuf, output: PathBuf },
    /// List system fonts discovered at runtime
    Fonts,
    /// Run native DeckCraft PPTX tool via JSON stdin/stdout (CLI parity with octos-pptx)
    #[command(name = "pptx-tool", alias = "pptx_tool")]
    PptxTool,
    /// Run native DesignCraft editorial publishing tool via JSON stdin/stdout
    #[command(name = "designcraft-tool", alias = "designcraft_tool")]
    DesigncraftTool,
    /// Run native GridCraft spreadsheet engine tool via JSON stdin/stdout
    #[command(name = "gridcraft-tool", alias = "gridcraft_tool")]
    GridcraftTool,
    /// Run native WordCraft document engine tool via JSON stdin/stdout
    #[command(name = "wordcraft-tool", alias = "wordcraft_tool")]
    WordcraftTool,
    /// Run native PdfCraft PDF engine tool via JSON stdin/stdout
    #[command(name = "pdfcraft-tool", alias = "pdfcraft_tool")]
    PdfcraftTool,
    /// Run the DeckCraft headless MCP server over stdio
    #[command(name = "deckcraft-mcp")]
    DeckcraftMcp,
    /// Emit the zero-dependency pure-Rust restyle SDK source file (`restyle_sdk.rs`)
    #[command(name = "restyle-sdk")]
    RestyleSdk {
        #[arg(default_value = "restyle_sdk.rs")]
        output: PathBuf,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum CreateSpec {
    Docx(docx::DocxInput),
    Xlsx(xlsx::XlsxInput),
    Pptx(pptx::PptxInput),
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "octos_office=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let workspace = match cli.workspace {
        Some(p) => p,
        None => std::env::current_dir()?,
    };

    match cli.command.unwrap_or(Command::Mcp { http: None }) {
        Command::Mcp { http } => {
            let server = Arc::new(mcp::McpServer::new(workspace));
            match http {
                Some(bind) => mcp::serve_http(server, &bind).await,
                None => mcp::serve_stdio(server).await,
            }
        }
        Command::Create { spec } => {
            let raw = std::fs::read_to_string(&spec)?;
            let parsed: CreateSpec = serde_json::from_str(&raw)?;
            let out = match parsed {
                CreateSpec::Docx(input) => docx::generate(input, &workspace)?,
                CreateSpec::Xlsx(input) => xlsx::generate(input, &workspace)?,
                CreateSpec::Pptx(input) => pptx::generate(input, &workspace)?,
            };
            println!("{}", out.display());
            Ok(())
        }
        Command::Extract { file } => {
            println!("{}", read::extract_text(&file)?);
            Ok(())
        }
        Command::Unpack { file, output_dir } => {
            let n = read::unpack_ooxml(&file, &output_dir)?;
            println!("Unpacked {n} files into {}", output_dir.display());
            Ok(())
        }
        Command::Pack { input_dir, output } => {
            let n = read::pack_ooxml(&input_dir, &output)?;
            println!("Packed {n} files into {}", output.display());
            Ok(())
        }
        Command::Fonts => {
            let list = fonts::discover_system_fonts();
            for f in &list {
                println!("{}", f.display());
            }
            if list.is_empty() {
                eprintln!(
                    "No system fonts found (set OCTOS_OFFICE_FONT_DIR to specify a font directory)."
                );
            }
            Ok(())
        }
        Command::PptxTool => {
            let code = pptx_bridge::run_pptx_cli(&workspace)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::DesigncraftTool => {
            let code = designcraft_bridge::run_designcraft_cli(&workspace)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::GridcraftTool => {
            let code = gridcraft_bridge::run_gridcraft_cli(&workspace)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::WordcraftTool => {
            let code = wordcraft_bridge::run_wordcraft_cli(&workspace)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::PdfcraftTool => {
            let code = pdfcraft_bridge::run_pdfcraft_cli(&workspace)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::DeckcraftMcp => pptx_bridge::run_deckcraft_mcp(&workspace),
        Command::RestyleSdk { output } => {
            if let Some(parent) = output.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&output, octos_pptx::restyle::RESTYLE_SDK_TEMPLATE)?;
            println!("{}", output.display());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn roundtrip_docx_xlsx_pptx_and_mcp_list() {
        let dir = std::env::temp_dir().join(format!("octos-office-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let srv = mcp::McpServer::new(dir.clone());
        let list = srv
            .handle_message(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
            )
            .await
            .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);

        // Native GridCraft, WordCraft, and PdfCraft doctor checks via MCP
        for (tool_name, expected_engine) in [
            ("gridcraft_tool", "gridcraft"),
            ("wordcraft_tool", "wordcraft"),
            ("pdfcraft_tool", "pdfcraft"),
        ] {
            let resp = srv
                .handle_message(json!({
                    "jsonrpc": "2.0", "id": 12, "method": "tools/call",
                    "params": {
                        "name": tool_name,
                        "arguments": { "action": "doctor" }
                    }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], false, "{tool_name}: {resp}");
            let body: serde_json::Value =
                serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(body["runtime"], "rust");
            assert_eq!(body["engine"], expected_engine);
            assert_eq!(body["external_cli_required"], false);
        }

        // Native DesignCraft editorial doctor + build check via MCP
        let dc_doc = srv
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 11, "method": "tools/call",
                "params": {
                    "name": "designcraft_tool",
                    "arguments": { "action": "doctor" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(dc_doc["result"]["isError"], false);
        let dc_json: serde_json::Value =
            serde_json::from_str(dc_doc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(dc_json["runtime"], "rust");
        assert_eq!(dc_json["engine"], "designcraft");
        assert_eq!(dc_json["external_cli_required"], false);

        // Native DeckCraft PPTX doctor check via MCP
        let r = srv
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 10, "method": "tools/call",
                "params": {
                    "name": "pptx_tool",
                    "arguments": { "action": "doctor" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(r["result"]["isError"], false);
        let doc_text = r["result"]["content"][0]["text"].as_str().unwrap();
        let doc_json: serde_json::Value = serde_json::from_str(doc_text).unwrap();
        assert_eq!(doc_json["runtime"], "rust");
        assert_eq!(doc_json["python_required"], false);
        assert_eq!(doc_json["libreoffice_required"], false);

        // DOCX generate + extract
        let r = srv
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {
                    "name": "office_create_docx",
                    "arguments": { "output": "a.docx", "title": "Quarterly Report", "paragraphs": ["Revenue grew 42%."] }
                }
            }))
            .await
            .unwrap();
        assert_eq!(r["result"]["isError"], false);
        let text = read::extract_text(&dir.join("a.docx")).unwrap();
        assert!(text.contains("Quarterly Report"));
        assert!(text.contains("Revenue grew 42%."));

        // XLSX generate + extract
        let r = srv
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "office_create_xlsx",
                    "arguments": {
                        "output": "b.xlsx",
                        "sheets": [{ "name": "Summary", "rows": [["Metric", "Value"], ["ARR", 1200]] }]
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(r["result"]["isError"], false);
        let text = read::extract_text(&dir.join("b.xlsx")).unwrap();
        assert!(text.contains("Summary"));
        assert!(text.contains("ARR"));
        assert!(text.contains("1200"));

        // PPTX generate + extract
        let r = srv
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "office_create_pptx",
                    "arguments": {
                        "output": "c.pptx",
                        "slides": [{ "title": "Octos v3-slim", "bullets": ["Lean core", "On-demand MCP extensions"] }]
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(r["result"]["isError"], false);
        let text = read::extract_text(&dir.join("c.pptx")).unwrap();
        assert!(text.contains("Octos v3-slim"));
        assert!(text.contains("On-demand MCP extensions"));

        // Unpack + repack
        let unpacked = dir.join("unpacked");
        let n = read::unpack_ooxml(&dir.join("c.pptx"), &unpacked).unwrap();
        assert!(n > 0);
        let repacked = dir.join("repacked.pptx");
        let m = read::pack_ooxml(&unpacked, &repacked).unwrap();
        assert_eq!(n, m);
        assert!(
            read::extract_text(&repacked)
                .unwrap()
                .contains("Octos v3-slim")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
