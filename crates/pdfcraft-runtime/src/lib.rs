//! Headless pure-Rust PdfCraft runtime for `octos-office`.
//!
//! Wraps `pdfcraft-automation` (`Automation`) directly in-process with strict workspace root
//! confinement (`Automation::with_root`), ergonomic high-level PDF actions (`inspect`,
//! `extract_text`, `render`, `export`, `combine`, `split`), full passthrough to all 100+
//! native PdfCraft tools (`tools`, `describe`, `run`), and pure-Rust contact-sheet previews.

use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use eyre::{Result, bail, eyre};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImage, GenericImageView, Rgb, RgbImage};
use pdfcraft_automation::{Automation, Content};
use serde_json::{Value, json};

const ENGINE_VERSION: &str = "0.24.0";
const DEFAULT_DPI: f64 = 120.0;
const DEFAULT_PREVIEW_MAX_DIM: u32 = 1600;
const MAX_INLINE_PREVIEW_BYTES: usize = 4 * 1024 * 1024;

pub struct Context {
    workspace: PathBuf,
    canon_workspace: PathBuf,
}

impl Context {
    pub fn new(workspace: &Path) -> Result<Self> {
        std::fs::create_dir_all(workspace)?;
        let canon_workspace = workspace.canonicalize()?;
        Ok(Self {
            workspace: workspace.to_path_buf(),
            canon_workspace,
        })
    }

    pub fn execute_top_level(&mut self, request: Value) -> Result<Value> {
        let action = request
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("help");

        match action {
            "help" => Ok(action_help()),
            "doctor" => self.action_doctor(),
            "tools" | "commands" => self.action_tools(&request),
            "describe" => self.action_describe(&request),
            "inspect" => self.action_inspect(&request),
            "extract_text" => self.action_extract_text(&request),
            "render" => self.action_render(&request),
            "export" => self.action_export(&request),
            "combine" | "merge" => self.action_combine(&request),
            "split" => self.action_split(&request),
            "run" => self.action_run(&request),
            other => bail!(
                "unknown pdfcraft_tool action `{other}` (expected one of: help, doctor, tools, describe, inspect, extract_text, render, export, combine, split, run)"
            ),
        }
    }

    fn new_automation(&self) -> Result<Automation> {
        Automation::new()
            .with_root(&self.canon_workspace)
            .map_err(|e| eyre!("failed to initialize PdfCraft automation root: {e}"))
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

    fn open_doc(auto: &mut Automation, path: &str, password: Option<&str>) -> Result<(u64, Value)> {
        let mut args = json!({ "path": path });
        if let Some(pw) = password {
            args["password"] = json!(pw);
        }
        let info = call_json(auto, "doc_open", &args)?;
        let doc_id = info
            .get("doc")
            .or_else(|| info.get("id"))
            .and_then(Value::as_u64)
            .ok_or_else(|| eyre!("doc_open returned no document id"))?;
        Ok((doc_id, info))
    }

    fn action_doctor(&self) -> Result<Value> {
        let all = pdfcraft_automation::tools();
        Ok(json!({
            "tool_success": true,
            "runtime": "rust",
            "engine": "pdfcraft",
            "engine_version": ENGINE_VERSION,
            "python_required": false,
            "poppler_required": false,
            "ghostscript_required": false,
            "external_cli_required": false,
            "tool_count": all.len(),
            "workspace": self.canon_workspace.to_string_lossy(),
            "export_formats": ["docx", "md", "html", "rtf", "pptx", "png"]
        }))
    }

    fn action_tools(&self, request: &Value) -> Result<Value> {
        let filter = request
            .get("filter")
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        let tools: Vec<Value> = pdfcraft_automation::tools()
            .iter()
            .filter(|t| {
                filter.as_ref().is_none_or(|f| {
                    t.name.to_lowercase().contains(f.as_str())
                        || t.title.to_lowercase().contains(f.as_str())
                        || t.description.to_lowercase().contains(f.as_str())
                })
            })
            .map(|t| {
                json!({
                    "name": t.name,
                    "title": t.title,
                    "description": t.description,
                    "read_only": t.read_only,
                    "destructive": t.destructive
                })
            })
            .collect();
        Ok(json!({
            "tool_success": true,
            "count": tools.len(),
            "tools": tools
        }))
    }

    fn action_describe(&self, request: &Value) -> Result<Value> {
        let name = request
            .get("tool")
            .or_else(|| request.get("command"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| eyre!("`describe` requires a non-empty `tool` name"))?;
        let all = pdfcraft_automation::tools();
        if let Some(t) = all.iter().find(|t| t.name == name) {
            Ok(json!({
                "tool_success": true,
                "tool": {
                    "name": t.name,
                    "title": t.title,
                    "description": t.description,
                    "read_only": t.read_only,
                    "destructive": t.destructive,
                    "input_schema": t.input_schema
                }
            }))
        } else {
            let prefix = name.split('_').next().unwrap_or("");
            let similar: Vec<&str> = all
                .iter()
                .map(|t| t.name)
                .filter(|n| n.starts_with(prefix))
                .take(20)
                .collect();
            bail!(
                "no PdfCraft tool `{name}`{}",
                if similar.is_empty() {
                    String::new()
                } else {
                    format!(" (similar: {})", similar.join(", "))
                }
            )
        }
    }

    fn action_inspect(&self, request: &Value) -> Result<Value> {
        let path_raw = request
            .get("path")
            .or_else(|| request.get("input"))
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`inspect` requires `path`"))?;
        let password = request.get("password").and_then(Value::as_str);

        let mut auto = self.new_automation()?;
        let (doc_id, opened) = Self::open_doc(&mut auto, path_raw, password)?;
        let info = call_json(&mut auto, "doc_info", &json!({ "doc": doc_id }))?;
        let word_count = call_json(&mut auto, "text_word_count", &json!({ "doc": doc_id })).ok();

        Ok(json!({
            "tool_success": true,
            "path": path_raw,
            "opened": opened,
            "info": info,
            "word_count": word_count
        }))
    }

    fn action_extract_text(&self, request: &Value) -> Result<Value> {
        let path_raw = request
            .get("path")
            .or_else(|| request.get("input"))
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`extract_text` requires `path`"))?;
        let password = request.get("password").and_then(Value::as_str);

        let mut auto = self.new_automation()?;
        let (doc_id, opened) = Self::open_doc(&mut auto, path_raw, password)?;
        let mut args = json!({ "doc": doc_id });
        if let Some(pages) = request.get("pages") {
            args["pages"] = pages.clone();
        }
        if let Some(fmt) = request.get("format").and_then(Value::as_str)
            && fmt == "html"
        {
            args["format"] = json!("html");
        }
        let extracted = call_json(&mut auto, "text_extract", &args)?;
        Ok(json!({
            "tool_success": true,
            "path": path_raw,
            "page_count": opened.get("pages"),
            "extracted": extracted
        }))
    }

    fn action_render(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let path_raw = request
            .get("path")
            .or_else(|| request.get("input"))
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`render` requires `path` or `input`"))?;
        let password = request.get("password").and_then(Value::as_str);
        let dpi = request
            .get("dpi")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_DPI)
            .clamp(24.0, 600.0);

        let mut auto = self.new_automation()?;
        let (doc_id, opened) = Self::open_doc(&mut auto, path_raw, password)?;
        let page_count = opened.get("pages").and_then(Value::as_u64).unwrap_or(0) as usize;
        if page_count == 0 {
            bail!("PDF `{path_raw}` has 0 pages");
        }

        let target_pages: Vec<usize> = if let Some(p) = request.get("page").and_then(Value::as_u64)
        {
            vec![p as usize]
        } else if let Some(arr) = request.get("pages").and_then(Value::as_array) {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|p| p as usize)
                .collect()
        } else {
            (1..=page_count).collect()
        };
        if target_pages.is_empty() {
            bail!("no pages selected for `render`");
        }

        let out_dir = request
            .get("output_dir")
            .and_then(Value::as_str)
            .map(|raw| self.resolve_confined_write(raw))
            .transpose()?;
        if let Some(dir) = &out_dir {
            std::fs::create_dir_all(dir)?;
        }
        let single_out = request
            .get("output")
            .and_then(Value::as_str)
            .map(|raw| self.resolve_confined_write(raw))
            .transpose()?;

        let mut rendered_pages = Vec::new();
        let mut rendered_images = Vec::new();
        let mut model_media = Vec::new();
        let attach_default = request.get("gallery").is_some() || target_pages.len() == 1;
        let attach = request
            .get("attach_media")
            .and_then(Value::as_bool)
            .unwrap_or(attach_default);

        for &page_num in &target_pages {
            let items = auto
                .call(
                    "page_render",
                    &json!({ "doc": doc_id, "page": page_num, "dpi": dpi }),
                )
                .map_err(|e| eyre!("page_render page {page_num} failed: {e}"))?;

            let mut png_bytes: Option<(Vec<u8>, u32, u32)> = None;
            let mut warnings: Option<Value> = None;
            for item in items {
                match item {
                    Content::Png {
                        data,
                        width,
                        height,
                    } => png_bytes = Some((data, width, height)),
                    Content::Json(v) => warnings = v.get("warnings").cloned(),
                }
            }
            let (data, width, height) = png_bytes
                .ok_or_else(|| eyre!("page_render returned no PNG for page {page_num}"))?;
            let dyn_img = image::load_from_memory(&data)
                .map_err(|e| eyre!("failed to decode rendered page {page_num}: {e}"))?;

            let dest = if target_pages.len() == 1 {
                if let Some(p) = &single_out {
                    Some(p.clone())
                } else if let Some(dir) = &out_dir {
                    Some(dir.join(format!("page-{page_num:03}.png")))
                } else if attach && request.get("gallery").is_none() {
                    Some(self.temp_preview_path(&format!("pdf-page-{page_num:03}.png"))?)
                } else {
                    None
                }
            } else {
                out_dir
                    .as_ref()
                    .map(|dir| dir.join(format!("page-{page_num:03}.png")))
            };

            if let Some(p) = &dest {
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(p, &data)?;
                if target_pages.len() == 1 && attach && request.get("gallery").is_none() {
                    let preview = self.prepare_inline_preview(p, DEFAULT_PREVIEW_MAX_DIM)?;
                    model_media.push(json!(self.rel_display(&preview)));
                }
            }

            rendered_pages.push(json!({
                "page": page_num,
                "width": width,
                "height": height,
                "bytes": data.len(),
                "path": dest.as_ref().map(|p| self.rel_display(p)),
                "warnings": warnings
            }));
            rendered_images.push(dyn_img);
        }

        let gallery_info = if let Some(gal_raw) = request.get("gallery").and_then(Value::as_str) {
            let gal_path = self.resolve_confined_write(gal_raw)?;
            let cols = request
                .get("gallery_columns")
                .and_then(Value::as_u64)
                .unwrap_or(3) as usize;
            let tile_w = request
                .get("gallery_tile_width")
                .and_then(Value::as_u64)
                .unwrap_or(860) as u32;
            let (gw, gh, gbytes) =
                compose_contact_sheet_images(&rendered_images, &gal_path, cols, tile_w)?;
            if attach {
                let preview = self.prepare_inline_preview(&gal_path, DEFAULT_PREVIEW_MAX_DIM)?;
                model_media.push(json!(self.rel_display(&preview)));
            }
            Some(json!({
                "path": self.rel_display(&gal_path),
                "width": gw,
                "height": gh,
                "bytes": gbytes
            }))
        } else {
            None
        };

        Ok(json!({
            "tool_success": true,
            "path": path_raw,
            "page_count": page_count,
            "rendered_pages": rendered_pages,
            "gallery": gallery_info,
            "model_media": model_media,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        }))
    }

    fn action_export(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let path_raw = request
            .get("path")
            .or_else(|| request.get("input"))
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`export` requires `path` or `input`"))?;
        let output_raw = request
            .get("output")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`export` requires `output`"))?;
        let password = request.get("password").and_then(Value::as_str);

        let out_path = self.resolve_confined_write(output_raw)?;
        let out_rel = self.rel_display(&out_path);

        let mut auto = self.new_automation()?;
        let (doc_id, _opened) = Self::open_doc(&mut auto, path_raw, password)?;
        let mut args = json!({ "doc": doc_id, "path": out_rel });
        if let Some(mode) = request.get("html_mode").and_then(Value::as_str) {
            args["html_mode"] = json!(mode);
        }
        let result = call_json(&mut auto, "doc_export_office", &args)?;
        let bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        Ok(json!({
            "tool_success": true,
            "input": path_raw,
            "output": out_rel,
            "bytes": bytes,
            "result": result,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        }))
    }

    fn action_combine(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let inputs = request
            .get("inputs")
            .and_then(Value::as_array)
            .ok_or_else(|| eyre!("`combine` requires `inputs` array (at least 2 files)"))?;
        if inputs.len() < 2 {
            bail!("`combine` requires at least 2 input paths");
        }
        let output_raw = request
            .get("output")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`combine` requires `output`"))?;
        let out_path = self.resolve_confined_write(output_raw)?;
        let out_rel = self.rel_display(&out_path);

        let mut auto = self.new_automation()?;
        let result = call_json(
            &mut auto,
            "doc_combine",
            &json!({ "paths": inputs, "out": out_rel }),
        )?;
        let bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        Ok(json!({
            "tool_success": true,
            "output": out_rel,
            "bytes": bytes,
            "result": result,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        }))
    }

    fn action_split(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let path_raw = request
            .get("path")
            .or_else(|| request.get("input"))
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`split` requires `path`"))?;
        let out_dir_raw = request
            .get("output_dir")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`split` requires `output_dir`"))?;
        let password = request.get("password").and_then(Value::as_str);

        let out_dir = self.resolve_confined_write(out_dir_raw)?;
        std::fs::create_dir_all(&out_dir)?;
        let out_dir_rel = self.rel_display(&out_dir);

        let mut auto = self.new_automation()?;
        let (doc_id, _opened) = Self::open_doc(&mut auto, path_raw, password)?;
        let mut args = json!({ "doc": doc_id, "out_dir": out_dir_rel });
        if let Some(every) = request.get("every") {
            args["every"] = every.clone();
        }
        if let Some(before) = request.get("before") {
            args["before"] = before.clone();
        }
        if let Some(bookmarks) = request.get("bookmarks") {
            args["bookmarks"] = bookmarks.clone();
        }
        if let Some(max_mb) = request.get("max_mb") {
            args["max_mb"] = max_mb.clone();
        }
        if request.get("every").is_none()
            && request.get("before").is_none()
            && request.get("bookmarks").is_none()
            && request.get("max_mb").is_none()
        {
            args["every"] = json!(1);
        }
        let result = call_json(&mut auto, "doc_split", &args)?;
        Ok(json!({
            "tool_success": true,
            "path": path_raw,
            "output_dir": out_dir_rel,
            "result": result,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        }))
    }

    fn action_run(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let mut auto = self.new_automation()?;
        let mut opened_doc_id: Option<u64> = None;

        if let Some(open_raw) = request.get("open").and_then(Value::as_str) {
            let password = request.get("password").and_then(Value::as_str);
            let (id, _) = Self::open_doc(&mut auto, open_raw, password)?;
            opened_doc_id = Some(id);
        }

        let steps: Vec<(String, Value)> =
            if let Some(arr) = request.get("steps").and_then(Value::as_array) {
                let mut list = Vec::with_capacity(arr.len());
                for (idx, st) in arr.iter().enumerate() {
                    let tool = st
                        .get("tool")
                        .and_then(Value::as_str)
                        .ok_or_else(|| eyre!("steps[{idx}] requires `tool`"))?
                        .to_string();
                    let args = st.get("args").cloned().unwrap_or_else(|| json!({}));
                    list.push((tool, args));
                }
                list
            } else if let Some(tool) = request.get("tool").and_then(Value::as_str) {
                let args = request.get("args").cloned().unwrap_or_else(|| json!({}));
                vec![(tool.to_string(), args)]
            } else {
                bail!("`run` requires `tool` (and optional `args`) or `steps`");
            };

        let out_dir = request
            .get("output_dir")
            .and_then(Value::as_str)
            .map(|raw| self.resolve_confined_write(raw))
            .transpose()?;
        if let Some(dir) = &out_dir {
            std::fs::create_dir_all(dir)?;
        }

        let attach = request
            .get("attach_media")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut results = Vec::with_capacity(steps.len());
        let mut model_media = Vec::new();
        let mut image_counter = 0usize;

        for (tool, mut args) in steps {
            if let Some(doc_id) = opened_doc_id
                && let Some(obj) = args.as_object_mut()
                && !obj.contains_key("doc")
                && tool_expects_doc(&tool)
            {
                obj.insert("doc".into(), json!(doc_id));
            }

            let items = auto
                .call(&tool, &args)
                .map_err(|e| eyre!("pdfcraft tool `{tool}` failed: {e}"))?;

            let mut step_jsons = Vec::new();
            let mut step_images = Vec::new();
            for item in items {
                match item {
                    Content::Json(v) => {
                        if (tool == "doc_open" || tool == "doc_create")
                            && let Some(id) =
                                v.get("doc").or_else(|| v.get("id")).and_then(Value::as_u64)
                        {
                            opened_doc_id = Some(id);
                        }
                        step_jsons.push(v);
                    }
                    Content::Png {
                        data,
                        width,
                        height,
                    } => {
                        image_counter += 1;
                        let dest = if let Some(dir) = &out_dir {
                            dir.join(format!("image-{image_counter:03}.png"))
                        } else {
                            self.temp_preview_path(&format!("pdfcraft-{image_counter:03}.png"))?
                        };
                        std::fs::write(&dest, &data)?;
                        let rel = self.rel_display(&dest);
                        if attach {
                            let preview =
                                self.prepare_inline_preview(&dest, DEFAULT_PREVIEW_MAX_DIM)?;
                            model_media.push(json!(self.rel_display(&preview)));
                        }
                        step_images.push(json!({
                            "path": rel,
                            "width": width,
                            "height": height,
                            "bytes": data.len()
                        }));
                    }
                }
            }
            results.push(json!({
                "tool": tool,
                "result": if step_jsons.len() == 1 { step_jsons.into_iter().next().unwrap_or(Value::Null) } else { Value::Array(step_jsons) },
                "images": step_images
            }));
        }

        let saved = if let Some(save_raw) = request.get("save").and_then(Value::as_str) {
            let doc_id = opened_doc_id
                .ok_or_else(|| eyre!("`save` requested, but no document is open in this run"))?;
            let out_path = self.resolve_confined_write(save_raw)?;
            let out_rel = self.rel_display(&out_path);
            let res = call_json(
                &mut auto,
                "doc_save",
                &json!({ "doc": doc_id, "path": out_rel }),
            )?;
            let bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            Some(json!({
                "path": out_rel,
                "bytes": bytes,
                "result": res
            }))
        } else {
            None
        };

        Ok(json!({
            "tool_success": true,
            "steps": results,
            "saved": saved,
            "model_media": model_media,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        }))
    }

    fn temp_preview_path(&self, filename: &str) -> Result<PathBuf> {
        let dir = self.canon_workspace.join(".pdfcraft_tmp");
        std::fs::create_dir_all(&dir)?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Ok(dir.join(format!("{ts}-{filename}")))
    }

    fn prepare_inline_preview(&self, source: &Path, max_dim: u32) -> Result<PathBuf> {
        let img = image::open(source)
            .map_err(|e| eyre!("failed to decode preview `{}`: {e}", source.display()))?;
        let (w, h) = img.dimensions();
        let meta_len = std::fs::metadata(source).map(|m| m.len()).unwrap_or(0) as usize;
        if w <= max_dim
            && h <= max_dim
            && meta_len > 0
            && meta_len <= MAX_INLINE_PREVIEW_BYTES
            && source
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
        {
            return Ok(source.to_path_buf());
        }

        let resized = if w > max_dim || h > max_dim {
            img.resize(max_dim, max_dim, FilterType::Lanczos3)
        } else {
            img
        };
        let rgb = resized.to_rgb8();
        let out = self.temp_preview_path("preview.jpg")?;
        for q in [86u8, 72, 58] {
            let mut buf = Cursor::new(Vec::new());
            let mut enc = JpegEncoder::new_with_quality(&mut buf, q);
            enc.encode_image(&rgb)?;
            let bytes = buf.into_inner();
            if bytes.len() <= MAX_INLINE_PREVIEW_BYTES || q == 58 {
                std::fs::write(&out, &bytes)?;
                break;
            }
        }
        Ok(out)
    }
}

fn tool_expects_doc(name: &str) -> bool {
    pdfcraft_automation::tools()
        .iter()
        .find(|t| t.name == name)
        .is_some_and(|t| {
            t.input_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| p.contains_key("doc"))
        })
}

fn call_json(auto: &mut Automation, tool: &str, args: &Value) -> Result<Value> {
    let items = auto
        .call(tool, args)
        .map_err(|e| eyre!("pdfcraft `{tool}` failed: {e}"))?;
    for item in items {
        if let Content::Json(v) = item {
            return Ok(v);
        }
    }
    Ok(json!({}))
}

fn compose_contact_sheet_images(
    images: &[DynamicImage],
    out_path: &Path,
    columns: usize,
    tile_width: u32,
) -> Result<(u32, u32, usize)> {
    if images.is_empty() {
        bail!("cannot compose contact sheet from 0 images");
    }
    let cols = columns.max(1).min(images.len());
    let rows = images.len().div_ceil(cols);
    let pad = 20u32;
    let tile_w = tile_width.clamp(240, 2000);

    let mut resized: Vec<RgbImage> = Vec::with_capacity(images.len());
    let mut tile_h = 0u32;
    for img in images {
        let (w, h) = img.dimensions();
        let nh = ((h as f64 / w.max(1) as f64) * tile_w as f64)
            .round()
            .max(1.0) as u32;
        let thumb = img.resize_exact(tile_w, nh, FilterType::Lanczos3).to_rgb8();
        tile_h = tile_h.max(thumb.height());
        resized.push(thumb);
    }

    let canvas_w = pad + (cols as u32) * (tile_w + pad);
    let canvas_h = pad + (rows as u32) * (tile_h + pad);
    let mut canvas = RgbImage::from_pixel(canvas_w, canvas_h, Rgb([235, 238, 242]));

    for (idx, thumb) in resized.iter().enumerate() {
        let r = (idx / cols) as u32;
        let c = (idx % cols) as u32;
        let x = pad + c * (tile_w + pad);
        let y = pad + r * (tile_h + pad);
        canvas.copy_from(thumb, x, y)?;
    }

    let mut buf = Cursor::new(Vec::new());
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 88);
    enc.encode_image(&canvas)?;
    let bytes = buf.into_inner();
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, &bytes)?;
    Ok((canvas_w, canvas_h, bytes.len()))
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
        "engine": "pdfcraft",
        "engine_version": ENGINE_VERSION,
        "actions": [
            "help — show this overview",
            "doctor — inspect PdfCraft runtime capabilities and tool count",
            "tools — search all 100+ native PdfCraft automation tools (`filter`)",
            "describe — inspect the JSON Schema of one PdfCraft tool (`tool`)",
            "inspect — read metadata, page sizes, bookmarks, fonts, forms, and word count (`path`)",
            "extract_text — extract reading-order text or HTML (`path`, optional `pages`, `format`)",
            "render — rasterize page PNGs and optional contact-sheet gallery with inline MCP preview (`path`, `page`/`pages`, `dpi`, `gallery`)",
            "export — convert PDF to .docx, .md, .html, .rtf, or .pptx (`path`, `output`)",
            "combine — combine multiple PDFs/images into one PDF (`inputs`, `output`)",
            "split — split a PDF into multiple files (`path`, `output_dir`, `every`/`before`/`bookmarks`/`max_mb`)",
            "run — invoke any PdfCraft tool or multi-step pipeline (`open`, `tool`/`steps`, `save`)"
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "octos-pdfcraft-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn create_inspect_extract_render_combine_split_and_export_pdf() {
        let ws = temp_workspace("roundtrip");
        let mut ctx = Context::new(&ws).unwrap();

        let doc = ctx
            .execute_top_level(json!({ "action": "doctor" }))
            .unwrap();
        assert_eq!(doc["tool_success"], true);
        assert_eq!(doc["engine"], "pdfcraft");
        assert!(doc["tool_count"].as_u64().unwrap() > 50);

        // Create two PDFs via `run` + `doc_create` + `save`.
        let p1 = ctx
            .execute_top_level(json!({
                "action": "run",
                "steps": [
                    { "tool": "doc_create", "args": { "from": "text", "text": "Octos Office PdfCraft\nPage one content." } }
                ],
                "save": "out/one.pdf"
            }))
            .unwrap();
        assert_eq!(p1["tool_success"], true);
        assert!(ws.join("out/one.pdf").is_file());

        let p2 = ctx
            .execute_top_level(json!({
                "action": "run",
                "steps": [
                    { "tool": "doc_create", "args": { "from": "text", "text": "Second document content." } }
                ],
                "save": "out/two.pdf"
            }))
            .unwrap();
        assert_eq!(p2["tool_success"], true);

        // Combine both PDFs into a 2-page PDF.
        let combined = ctx
            .execute_top_level(json!({
                "action": "combine",
                "inputs": ["out/one.pdf", "out/two.pdf"],
                "output": "out/combined.pdf"
            }))
            .unwrap();
        assert_eq!(combined["tool_success"], true);
        assert!(ws.join("out/combined.pdf").is_file());

        // Inspect & extract text.
        let inspected = ctx
            .execute_top_level(json!({
                "action": "inspect",
                "path": "out/combined.pdf"
            }))
            .unwrap();
        assert_eq!(inspected["opened"]["pages"], 2);

        let extracted = ctx
            .execute_top_level(json!({
                "action": "extract_text",
                "path": "out/combined.pdf"
            }))
            .unwrap();
        let raw_json = serde_json::to_string(&extracted).unwrap();
        assert!(raw_json.contains("Octos Office PdfCraft"), "{raw_json}");
        assert!(raw_json.contains("Second document content"), "{raw_json}");

        // Render pages + contact sheet gallery.
        let rendered = ctx
            .execute_top_level(json!({
                "action": "render",
                "path": "out/combined.pdf",
                "output_dir": "out/pages",
                "gallery": "out/gallery.jpg"
            }))
            .unwrap();
        assert_eq!(rendered["rendered_pages"].as_array().unwrap().len(), 2);
        assert!(ws.join("out/pages/page-001.png").is_file());
        assert!(ws.join("out/gallery.jpg").is_file());
        assert!(!rendered["model_media"].as_array().unwrap().is_empty());

        // Export PDF to Markdown.
        let exported = ctx
            .execute_top_level(json!({
                "action": "export",
                "path": "out/combined.pdf",
                "output": "out/combined.md"
            }))
            .unwrap();
        assert_eq!(exported["tool_success"], true);
        assert!(ws.join("out/combined.md").is_file());

        // Split back into 1-page parts.
        let split = ctx
            .execute_top_level(json!({
                "action": "split",
                "path": "out/combined.pdf",
                "output_dir": "out/split",
                "every": 1
            }))
            .unwrap();
        assert_eq!(split["tool_success"], true);

        // Workspace confinement check.
        let escape = ctx.execute_top_level(json!({
            "action": "inspect",
            "path": "../outside.pdf"
        }));
        assert!(escape.is_err());

        let _ = std::fs::remove_dir_all(&ws);
    }
}
