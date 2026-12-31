//! Headless pure-Rust GridCraft spreadsheet runtime for `octos-office`.
//!
//! Wraps `gridcraft-engine` directly in-process with workspace path confinement
//! (`AutomationRoots`), real Excel formula recalculation across 400+ functions,
//! formula error auditing, declarative multi-sheet authoring, full command scripting,
//! and native XLSX/CSV/HTML/JSON/PDF export.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use eyre::{Result, bail, eyre};
use gridcraft_engine::file_access::{self, AutomationRoots};
use gridcraft_engine::{Session, Target};
use serde_json::{Value, json};

const ENGINE_VERSION: &str = "0.20.0";

pub struct Context {
    workspace: PathBuf,
    canon_workspace: PathBuf,
    roots: Arc<AutomationRoots>,
}

impl Context {
    pub fn new(workspace: &Path) -> Result<Self> {
        std::fs::create_dir_all(workspace)?;
        let canon_workspace = workspace.canonicalize()?;
        let roots = AutomationRoots::new(
            Some(canon_workspace.as_path()),
            Some(canon_workspace.as_path()),
        )
        .map_err(|e| eyre!("failed to initialize GridCraft automation roots: {e}"))?
        .unwrap_or_else(AutomationRoots::none);
        Ok(Self {
            workspace: workspace.to_path_buf(),
            canon_workspace,
            roots,
        })
    }

    pub fn execute_top_level(&mut self, request: Value) -> Result<Value> {
        let action = request
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("help");

        let roots = Arc::clone(&self.roots);
        file_access::confine(Some(&roots), || match action {
            "help" => Ok(action_help()),
            "doctor" => self.action_doctor(),
            "commands" => self.action_commands(&request),
            "describe" => self.action_describe(&request),
            "functions" => self.action_functions(&request),
            "inspect" => self.action_inspect(&request),
            "read" => self.action_read(&request),
            "evaluate" => self.action_evaluate(&request),
            "build" => self.action_build(&request),
            other => bail!(
                "unknown gridcraft_tool action `{other}` (expected one of: help, doctor, commands, describe, functions, inspect, read, evaluate, build)"
            ),
        })
    }

    fn resolve_confined_read(&self, raw: &str) -> Result<PathBuf> {
        let candidate = self.join_raw(raw)?;
        let canon = candidate
            .canonicalize()
            .map_err(|e| eyre!("cannot open `{raw}`: {e}"))?;
        if !canon.starts_with(&self.canon_workspace) {
            bail!("path `{raw}` escapes workspace root");
        }
        Ok(canon)
    }

    fn resolve_confined_write(&self, raw: &str) -> Result<PathBuf> {
        let candidate = self.join_raw(raw)?;
        let mut existing = candidate.clone();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !existing.exists() {
            let name = existing
                .file_name()
                .ok_or_else(|| eyre!("invalid output path `{raw}`"))?
                .to_os_string();
            tail.push(name);
            existing = existing
                .parent()
                .ok_or_else(|| eyre!("invalid output path `{raw}`"))?
                .to_path_buf();
        }
        let mut resolved = existing
            .canonicalize()
            .map_err(|e| eyre!("cannot resolve parent of `{raw}`: {e}"))?;
        for seg in tail.into_iter().rev() {
            resolved.push(seg);
        }
        if !resolved.starts_with(&self.canon_workspace) {
            bail!("output path `{raw}` escapes workspace root");
        }
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(resolved)
    }

    fn join_raw(&self, raw: &str) -> Result<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("empty path");
        }
        let p = Path::new(trimmed);
        for comp in p.components() {
            if matches!(comp, Component::ParentDir) {
                let candidate = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    self.canon_workspace.join(p)
                };
                let normalized = lexical_normalize(&candidate);
                if !normalized.starts_with(&self.canon_workspace) {
                    bail!("path `{raw}` escapes workspace root");
                }
            }
        }
        Ok(if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.canon_workspace.join(p)
        })
    }

    fn rel_display(&self, path: &Path) -> String {
        path.strip_prefix(&self.canon_workspace)
            .or_else(|_| path.strip_prefix(&self.workspace))
            .unwrap_or(path)
            .to_string_lossy()
            .to_string()
    }

    fn open_session(&self, raw_path: &str, password: Option<&str>) -> Result<Session> {
        let resolved = self.resolve_confined_read(raw_path)?;
        let mut session = Session::new();
        let mut params = json!({ "path": resolved.to_string_lossy() });
        if let Some(pw) = password {
            params["password"] = json!(pw);
        }
        session
            .execute_headless_in(Target::Active, "file.open", params)
            .map_err(|e| eyre!("failed to open `{raw_path}`: {e}"))?;
        let _ = session.execute_headless_in(Target::Active, "formulas.calculateNow", json!({}));
        Ok(session)
    }

    fn action_doctor(&self) -> Result<Value> {
        let mut session = Session::new();
        let command_count = session.commands().len();
        let functions_val = session
            .execute_headless_in(Target::Active, "formulas.functions", json!({}))
            .unwrap_or_else(|_| json!([]));
        let function_count = functions_val.as_array().map_or(0, Vec::len);

        Ok(json!({
            "tool_success": true,
            "runtime": "rust",
            "engine": "gridcraft",
            "engine_version": ENGINE_VERSION,
            "python_required": false,
            "libreoffice_required": false,
            "external_cli_required": false,
            "command_count": command_count,
            "function_count": function_count,
            "workspace": self.canon_workspace.to_string_lossy(),
            "read_formats": ["xlsx", "xlsm", "xls", "xlsb", "ods", "csv", "tsv", "txt", "json"],
            "write_formats": ["xlsx", "csv", "tsv", "json", "html", "pdf"]
        }))
    }

    fn action_commands(&self, request: &Value) -> Result<Value> {
        let session = Session::new();
        let filter = request
            .get("filter")
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        let commands: Vec<Value> = session
            .commands()
            .into_iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .filter(|c| {
                filter
                    .as_ref()
                    .is_none_or(|f| c.to_string().to_lowercase().contains(f.as_str()))
            })
            .collect();
        Ok(json!({
            "tool_success": true,
            "count": commands.len(),
            "commands": commands
        }))
    }

    fn action_describe(&self, request: &Value) -> Result<Value> {
        let id = request
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| eyre!("`describe` requires a non-empty `command` id"))?;
        let session = Session::new();
        let all: Vec<Value> = session
            .commands()
            .into_iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect();
        if let Some(found) = all.iter().find(|c| c["id"] == id).cloned() {
            Ok(json!({
                "tool_success": true,
                "command": found
            }))
        } else {
            let prefix = id.split('.').next().unwrap_or("");
            let similar: Vec<String> = all
                .iter()
                .filter_map(|c| c["id"].as_str())
                .filter(|cid| cid.split('.').next() == Some(prefix))
                .take(20)
                .map(str::to_string)
                .collect();
            bail!(
                "no GridCraft command `{id}`{}",
                if similar.is_empty() {
                    String::new()
                } else {
                    format!(" (similar: {})", similar.join(", "))
                }
            )
        }
    }

    fn action_functions(&self, request: &Value) -> Result<Value> {
        let mut session = Session::new();
        let mut params = json!({});
        if let Some(cat) = request.get("category").and_then(Value::as_str) {
            params["category"] = json!(cat);
        }
        if let Some(q) = request.get("filter").and_then(Value::as_str) {
            params["search"] = json!(q);
        }
        let funcs = session
            .execute_headless_in(Target::Active, "formulas.functions", params)
            .map_err(|e| eyre!("formulas.functions failed: {e}"))?;
        let count = funcs.as_array().map_or(0, Vec::len);
        Ok(json!({
            "tool_success": true,
            "count": count,
            "functions": funcs
        }))
    }

    fn action_inspect(&self, request: &Value) -> Result<Value> {
        let path_raw = request
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`inspect` requires `path`"))?;
        let password = request.get("password").and_then(Value::as_str);
        let mut session = self.open_session(path_raw, password)?;
        let audit = audit_workbook(&mut session)?;
        Ok(json!({
            "tool_success": true,
            "path": path_raw,
            "audit": audit
        }))
    }

    fn action_read(&self, request: &Value) -> Result<Value> {
        let path_raw = request
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`read` requires `path`"))?;
        let password = request.get("password").and_then(Value::as_str);
        let mut session = self.open_session(path_raw, password)?;

        let mut params = json!({});
        if let Some(sheet) = request.get("sheet").and_then(Value::as_str) {
            params["sheet"] = json!(sheet);
            let _ = session.execute_headless_in(
                Target::Active,
                "sheet.activate",
                json!({ "sheet": sheet }),
            );
        }
        if let Some(range) = request.get("range").and_then(Value::as_str) {
            params["range"] = json!(range);
        }
        if let Some(f) = request.get("formulas").and_then(Value::as_bool) {
            params["formulas"] = json!(f);
        }
        params["formatted"] = json!(
            request
                .get("formatted")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        );

        let data = session
            .execute_headless_in(Target::Active, "sheet.read", params)
            .map_err(|e| eyre!("sheet.read failed: {e}"))?;

        let markdown = if request
            .get("markdown")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let mut md_params = json!({});
            if let Some(range) = request
                .get("range")
                .and_then(Value::as_str)
                .or_else(|| data.get("range").and_then(Value::as_str))
            {
                md_params["range"] = json!(range);
            }
            session
                .execute_headless_in(Target::Active, "edit.copyMarkdown", md_params)
                .ok()
                .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
        } else {
            None
        };

        Ok(json!({
            "tool_success": true,
            "path": path_raw,
            "data": data,
            "markdown": markdown
        }))
    }

    fn action_evaluate(&self, request: &Value) -> Result<Value> {
        let formula = request
            .get("formula")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`evaluate` requires `formula`"))?;
        let mut session = if let Some(path_raw) = request.get("path").and_then(Value::as_str) {
            let password = request.get("password").and_then(Value::as_str);
            self.open_session(path_raw, password)?
        } else {
            let mut s = Session::new();
            s.new_workbook();
            s
        };
        if let Some(sheet) = request.get("sheet").and_then(Value::as_str) {
            session
                .execute_headless_in(Target::Active, "sheet.activate", json!({ "sheet": sheet }))
                .map_err(|e| eyre!("cannot activate sheet `{sheet}`: {e}"))?;
        }
        let mut params = json!({ "formula": formula });
        if let Some(cell) = request.get("cell").and_then(Value::as_str) {
            params["cell"] = json!(cell);
        }
        let result = session
            .execute_headless_in(Target::Active, "formulas.evaluate", params)
            .map_err(|e| eyre!("formulas.evaluate failed: {e}"))?;
        Ok(json!({
            "tool_success": true,
            "formula": formula,
            "result": result
        }))
    }

    fn action_build(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let mut session = if let Some(open_raw) = request.get("open").and_then(Value::as_str) {
            let password = request.get("password").and_then(Value::as_str);
            self.open_session(open_raw, password)?
        } else {
            let mut s = Session::new();
            if let Some(sample) = request.get("sample").and_then(Value::as_str) {
                s.execute_headless_in(Target::Active, "file.new", json!({ "sample": sample }))
                    .map_err(|e| eyre!("file.new sample `{sample}` failed: {e}"))?;
            } else {
                s.new_workbook();
            }
            s
        };

        // Optional declarative `sheets` population before scripted `steps`.
        let mut replaced_default_sheet = false;
        if let Some(sheets) = request.get("sheets").and_then(Value::as_array) {
            let opened_existing = request.get("open").is_some() || request.get("sample").is_some();
            for (idx, sheet_spec) in sheets.iter().enumerate() {
                let name = sheet_spec
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| eyre!("sheets[{idx}] requires non-empty `name`"))?;

                if idx == 0 && !opened_existing && !replaced_default_sheet {
                    session
                        .execute_headless_in(
                            Target::Active,
                            "sheet.rename",
                            json!({ "name": name }),
                        )
                        .map_err(|e| eyre!("sheet.rename `{name}` failed: {e}"))?;
                    replaced_default_sheet = true;
                } else if session
                    .execute_headless_in(Target::Active, "sheet.activate", json!({ "sheet": name }))
                    .is_err()
                {
                    session
                        .execute_headless_in(
                            Target::Active,
                            "home.insertSheet",
                            json!({ "name": name }),
                        )
                        .map_err(|e| eyre!("home.insertSheet `{name}` failed: {e}"))?;
                    session
                        .execute_headless_in(
                            Target::Active,
                            "sheet.activate",
                            json!({ "sheet": name }),
                        )
                        .map_err(|e| eyre!("sheet.activate `{name}` failed: {e}"))?;
                }

                let rows = sheet_spec
                    .get("rows")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !rows.is_empty() {
                    let start = sheet_spec
                        .get("start")
                        .and_then(Value::as_str)
                        .unwrap_or("A1");
                    let parse = sheet_spec
                        .get("parse")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    session
                        .execute_headless_in(
                            Target::Active,
                            "range.setValues",
                            json!({
                                "range": start,
                                "values": rows,
                                "parse": parse
                            }),
                        )
                        .map_err(|e| eyre!("range.setValues on sheet `{name}` failed: {e}"))?;

                    let header_bold = sheet_spec
                        .get("header_bold")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if header_bold
                        && start.eq_ignore_ascii_case("A1")
                        && let Some(first_row) = rows.first().and_then(Value::as_array)
                        && !first_row.is_empty()
                    {
                        let end_col = col_index_to_letters(first_row.len().saturating_sub(1));
                        let header_range = format!("A1:{end_col}1");
                        let _ = session.execute_headless_in(
                            Target::Active,
                            "selection.set",
                            json!({ "range": header_range }),
                        );
                        let _ = session.execute_headless_in(
                            Target::Active,
                            "home.bold",
                            json!({ "on": true }),
                        );
                    }
                }
            }
        }

        // Optional ordered GridCraft engine `steps`.
        let keep_going = request
            .get("keep_going")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let steps = request
            .get("steps")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total_steps = steps.len();
        let mut results = Vec::with_capacity(total_steps);
        let mut failed: Option<(usize, String, String)> = None;

        for (idx, step) in steps.iter().enumerate() {
            let cmd = step
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| eyre!("steps[{idx}] requires `command`"))?;
            let params = step.get("params").cloned().unwrap_or_else(|| json!({}));
            match session.execute_headless_in(Target::Active, cmd, params) {
                Ok(val) => results.push(val),
                Err(err) => {
                    let msg = err.to_string();
                    if keep_going {
                        failed.get_or_insert_with(|| (idx, cmd.to_string(), msg.clone()));
                        results.push(json!({ "error": msg, "command": cmd }));
                    } else {
                        return Ok(json!({
                            "tool_success": false,
                            "completed": idx,
                            "total_steps": total_steps,
                            "failedIndex": idx,
                            "failedCommand": cmd,
                            "error": msg,
                            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
                        }));
                    }
                }
            }
        }

        // Full formula recalculation before saving or auditing.
        session
            .execute_headless_in(Target::Active, "formulas.calculateNow", json!({}))
            .map_err(|e| eyre!("formulas.calculateNow failed: {e}"))?;

        let mut exports = serde_json::Map::new();
        for (key, label, cmd) in [
            ("save", "workbook", "file.saveAs"),
            ("export_pdf", "pdf", "file.saveAs"),
            ("export_csv", "csv", "file.exportCsv"),
            ("export_html", "html", "file.exportHtml"),
            ("export_json", "json", "file.saveAs"),
        ] {
            if let Some(raw) = request.get(key).and_then(Value::as_str) {
                let out = self.resolve_confined_write(raw)?;
                let res = session
                    .execute_headless_in(
                        Target::Active,
                        cmd,
                        json!({ "path": out.to_string_lossy() }),
                    )
                    .map_err(|e| eyre!("{key} `{raw}` failed: {e}"))?;
                let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                exports.insert(
                    label.into(),
                    json!({
                        "path": self.rel_display(&out),
                        "bytes": bytes,
                        "warnings": res.get("warnings")
                    }),
                );
            }
        }

        let audit = audit_workbook(&mut session)?;

        let mut out = json!({
            "tool_success": failed.is_none(),
            "completed": results.len(),
            "total_steps": total_steps,
            "exports": exports,
            "audit": audit,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        });
        if let Some((idx, cmd, msg)) = failed {
            out["failedIndex"] = json!(idx);
            out["failedCommand"] = json!(cmd);
            out["error"] = json!(msg);
        }
        if request
            .get("include_results")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            out["results"] = Value::Array(results);
        }
        Ok(out)
    }
}

fn audit_workbook(session: &mut Session) -> Result<Value> {
    let inspect = session
        .execute_headless_in(Target::Active, "document.inspect", json!({}))
        .map_err(|e| eyre!("document.inspect failed: {e}"))?;
    let active_errors = session
        .execute_headless_in(Target::Active, "formulas.errorChecking", json!({}))
        .unwrap_or_else(|_| json!([]));

    let doc = session.doc().map_err(|e| eyre!("no open workbook: {e}"))?;
    let wb = &doc.wb;

    let mut total_cells = 0usize;
    let mut formula_cells = 0usize;
    let mut error_cells = Vec::new();
    let mut sheet_summaries = Vec::new();

    for sheet in &wb.sheets {
        let mut s_cells = 0usize;
        let mut s_formulas = 0usize;
        let mut s_errors = 0usize;
        for (cell_ref, cell) in sheet.cells.iter() {
            s_cells += 1;
            if cell.formula.is_some() {
                s_formulas += 1;
            }
            if let gridcraft_engine::core::Value::Error(err) = &cell.value {
                s_errors += 1;
                if error_cells.len() < 100 {
                    error_cells.push(json!({
                        "sheet": sheet.name,
                        "cell": cell_ref.to_string(),
                        "error": err.to_string(),
                        "formula": cell.formula
                    }));
                }
            }
        }
        total_cells += s_cells;
        formula_cells += s_formulas;
        sheet_summaries.push(json!({
            "name": sheet.name,
            "cells": s_cells,
            "formulas": s_formulas,
            "errors": s_errors
        }));
    }

    Ok(json!({
        "sheet_count": wb.sheets.len(),
        "total_cells": total_cells,
        "formula_cells": formula_cells,
        "error_count": error_cells.len(),
        "clean": error_cells.is_empty(),
        "errors": error_cells,
        "active_sheet_error_check": active_errors,
        "sheets": sheet_summaries,
        "inspect": inspect
    }))
}

fn col_index_to_letters(mut index: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (index % 26) as u8) as char);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    chars.into_iter().rev().collect()
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn action_help() -> Value {
    json!({
        "tool_success": true,
        "engine": "gridcraft",
        "engine_version": ENGINE_VERSION,
        "actions": [
            "help — show this overview",
            "doctor — inspect GridCraft runtime capabilities, command count, and Excel function count",
            "commands — search GridCraft engine commands (`filter`)",
            "describe — inspect parameters of one GridCraft command (`command`)",
            "functions — list supported Excel formula functions (`category`, `filter`)",
            "inspect — open a workbook, recalculate formulas, and audit all formula errors (`path`)",
            "read — read cell values, formulas, or a Markdown table (`path`, `sheet`, `range`, `formulas`, `markdown`)",
            "evaluate — evaluate an Excel formula against a workbook (`formula`, optional `path`, `sheet`, `cell`)",
            "build — create/edit a workbook via declarative `sheets` and/or `steps`, recalculate, audit errors, and export `.xlsx`/`.pdf`/`.csv`/`.html`/`.json`"
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "octos-gridcraft-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn build_recalculates_formulas_audits_errors_and_exports_xlsx_and_pdf() {
        let ws = temp_workspace("roundtrip");
        let mut ctx = Context::new(&ws).unwrap();

        let doc = ctx
            .execute_top_level(json!({ "action": "doctor" }))
            .unwrap();
        assert_eq!(doc["tool_success"], true);
        assert_eq!(doc["engine"], "gridcraft");
        assert!(doc["function_count"].as_u64().unwrap() > 100);

        let built = ctx
            .execute_top_level(json!({
                "action": "build",
                "sheets": [
                    {
                        "name": "Revenue",
                        "rows": [
                            ["Quarter", "Revenue", "Cost", "Profit"],
                            ["Q1", 100, 60, "=B2-C2"],
                            ["Q2", 150, 80, "=B3-C3"],
                            ["Total", "=SUM(B2:B3)", "=SUM(C2:C3)", "=SUM(D2:D3)"]
                        ]
                    }
                ],
                "save": "out/model.xlsx",
                "export_pdf": "out/model.pdf",
                "export_csv": "out/model.csv"
            }))
            .unwrap();
        assert_eq!(built["tool_success"], true);
        assert_eq!(built["audit"]["clean"], true);
        assert_eq!(built["audit"]["formula_cells"], 5);
        assert!(ws.join("out/model.xlsx").is_file());
        assert!(ws.join("out/model.pdf").is_file());
        assert!(ws.join("out/model.csv").is_file());

        // Re-open the saved XLSX and verify evaluated cached formula values.
        let read = ctx
            .execute_top_level(json!({
                "action": "read",
                "path": "out/model.xlsx",
                "range": "A1:D4",
                "markdown": true
            }))
            .unwrap();
        assert_eq!(read["tool_success"], true);
        let md = read["markdown"].as_str().unwrap_or("");
        assert!(md.contains("250"), "expected SUM(B2:B3)=250 in {md}");
        assert!(md.contains("110"), "expected SUM(D2:D3)=110 in {md}");

        // Verify formula error audit catches #DIV/0!.
        let err_build = ctx
            .execute_top_level(json!({
                "action": "build",
                "sheets": [
                    {
                        "name": "Broken",
                        "rows": [["Val", "Ratio"], [10, "=A2/0"]]
                    }
                ],
                "save": "out/broken.xlsx"
            }))
            .unwrap();
        assert_eq!(err_build["audit"]["clean"], false);
        assert_eq!(err_build["audit"]["error_count"], 1);
        assert_eq!(err_build["audit"]["errors"][0]["error"], "#DIV/0!");

        // Verify workspace path confinement blocks escapes.
        let escape = ctx.execute_top_level(json!({
            "action": "inspect",
            "path": "../outside.xlsx"
        }));
        assert!(escape.is_err());

        let _ = std::fs::remove_dir_all(&ws);
    }
}
