//! Headless pure-Rust WordCraft document engine and rasterizer for `octos-office`.
//!
//! Wraps `wordcraft-engine`, `wordcraft-doc`, and `wordcraft-render` directly in-process
//! with workspace path confinement (`AutomationRoots`), native Markdown/HTML/DOCX/DOC/ODT/RTF
//! import and export, PDF generation, and `vello_cpu` page PNG / contact-sheet visual rendering.

use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use eyre::{Result, bail, eyre};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImage, GenericImageView, Rgb, RgbImage, RgbaImage};
use serde_json::{Value, json};
use wordcraft_doc::Document;
use wordcraft_engine::Session;
use wordcraft_engine::file_access::{self, AutomationRoots};
use wordcraft_render::RenderOptions;

const ENGINE_VERSION: &str = "0.22.0";
const DEFAULT_SCALE: f32 = 1.5;
const DEFAULT_PREVIEW_MAX_DIM: u32 = 1600;
const MAX_INLINE_PREVIEW_BYTES: usize = 4 * 1024 * 1024;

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
        .map_err(|e| eyre!("failed to initialize WordCraft automation roots: {e}"))?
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
            "inspect" => self.action_inspect(&request),
            "convert" => self.action_convert(&request),
            "render" => self.action_render(&request),
            "build" => self.action_build(&request),
            other => bail!(
                "unknown wordcraft_tool action `{other}` (expected one of: help, doctor, commands, describe, inspect, convert, render, build)"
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
        let (doc, _encrypted) = wordcraft_engine::io::open_path_with(&resolved, password)
            .map_err(|e| eyre!("failed to open `{raw_path}`: {e}"))?;
        let mut session = Session::new(doc);
        session.path = Some(resolved);
        Ok(session)
    }

    fn action_doctor(&self) -> Result<Value> {
        let reg = wordcraft_engine::cmd::registry();
        Ok(json!({
            "tool_success": true,
            "runtime": "rust",
            "engine": "wordcraft",
            "engine_version": ENGINE_VERSION,
            "python_required": false,
            "libreoffice_required": false,
            "external_cli_required": false,
            "command_count": reg.all().len(),
            "workspace": self.canon_workspace.to_string_lossy(),
            "read_formats": ["docx", "docm", "dotx", "dotm", "doc", "dot", "odt", "ott", "rtf", "md", "html", "htm", "tex", "txt", "xml"],
            "write_formats": ["docx", "docm", "dotx", "dotm", "odt", "rtf", "md", "html", "tex", "txt", "xml", "pdf", "png", "json"]
        }))
    }

    fn action_commands(&self, request: &Value) -> Result<Value> {
        let reg = wordcraft_engine::cmd::registry();
        let filter = request
            .get("filter")
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        let commands: Vec<Value> = reg
            .all()
            .iter()
            .filter(|c| {
                filter.as_ref().is_none_or(|f| {
                    c.id.to_lowercase().contains(f.as_str())
                        || c.label.to_lowercase().contains(f.as_str())
                        || c.location.to_lowercase().contains(f.as_str())
                })
            })
            .map(|c| {
                json!({
                    "id": c.id,
                    "label": c.label,
                    "location": c.location,
                    "params": c.params,
                    "mutates": c.mutates
                })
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
        let reg = wordcraft_engine::cmd::registry();
        if let Some(c) = reg.get(id) {
            Ok(json!({
                "tool_success": true,
                "command": {
                    "id": c.id,
                    "label": c.label,
                    "location": c.location,
                    "shortcut": c.shortcut,
                    "params": c.params,
                    "mutates": c.mutates
                }
            }))
        } else {
            let prefix = id.split('.').next().unwrap_or("");
            let similar: Vec<&str> = reg
                .all()
                .iter()
                .map(|c| c.id)
                .filter(|cid| cid.split('.').next() == Some(prefix))
                .take(20)
                .collect();
            bail!(
                "no WordCraft command `{id}`{}",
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
        let include_text = request.get("text").and_then(Value::as_bool).unwrap_or(true);
        let mut session = self.open_session(path_raw, password)?;

        let inspect = session
            .run("document.inspect", &json!({ "text": false }))
            .map_err(|e| eyre!("document.inspect failed: {e}"))?;
        let layout_summary = session
            .run("document.layout", &json!({}))
            .unwrap_or_else(|_| json!({}));
        let layout = session.layout();
        let text = if include_text {
            wordcraft_engine::io::save_bytes("out.txt", &session.doc)
                .ok()
                .map(|b| String::from_utf8_lossy(&b).replace("\r\n", "\n"))
        } else {
            None
        };

        Ok(json!({
            "tool_success": true,
            "path": path_raw,
            "page_count": layout.pages.len(),
            "inspect": inspect,
            "layout": layout_summary,
            "text": text
        }))
    }

    fn action_convert(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let input_raw = request
            .get("input")
            .or_else(|| request.get("path"))
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`convert` requires `input`"))?;
        let output_raw = request
            .get("output")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`convert` requires `output`"))?;
        let password = request.get("password").and_then(Value::as_str);
        let markup = request
            .get("markup")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let comments = request
            .get("comments")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut session = self.open_session(input_raw, password)?;
        let out_path = self.resolve_confined_write(output_raw)?;
        let opts = wordcraft_engine::io::ExportOptions {
            markup,
            comments,
            ..Default::default()
        };
        let bytes =
            wordcraft_engine::io::save_bytes_opts(&out_path.to_string_lossy(), &session.doc, &opts)
                .map_err(|e| eyre!("convert `{input_raw}` -> `{output_raw}` failed: {e}"))?;
        std::fs::write(&out_path, &bytes)?;

        let page_count = session.layout().pages.len();
        Ok(json!({
            "tool_success": true,
            "input": input_raw,
            "output": self.rel_display(&out_path),
            "bytes": bytes.len(),
            "page_count": page_count,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        }))
    }

    fn action_render(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let input_raw = request
            .get("input")
            .or_else(|| request.get("path"))
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`render` requires `input` or `path`"))?;
        let password = request.get("password").and_then(Value::as_str);
        let scale = request
            .get("scale")
            .and_then(Value::as_f64)
            .map(|s| s as f32)
            .unwrap_or(DEFAULT_SCALE)
            .clamp(0.25, 4.0);

        let mut session = self.open_session(input_raw, password)?;
        let layout = session.layout();
        let page_count = layout.pages.len();
        if page_count == 0 {
            bail!("document `{input_raw}` laid out to 0 pages");
        }

        let mut rendered_pages = Vec::new();
        let mut rendered_images: Vec<DynamicImage> = Vec::new();
        let mut model_media = Vec::new();
        let attach_default = request.get("gallery").is_some() || request.get("page").is_some();
        let attach = request
            .get("attach_media")
            .and_then(Value::as_bool)
            .unwrap_or(attach_default);

        if let Some(page_num) = request.get("page").and_then(Value::as_u64) {
            let idx = (page_num as usize).saturating_sub(1);
            let page = layout
                .pages
                .get(idx)
                .ok_or_else(|| eyre!("page {page_num} out of range (1..={page_count})"))?;
            let out_path = if let Some(raw) = request.get("output").and_then(Value::as_str) {
                self.resolve_confined_write(raw)?
            } else {
                self.temp_preview_path(&format!("wordcraft-page-{:03}.png", idx + 1))?
            };
            let (meta, dyn_img) =
                render_word_page(&session.doc, page, idx, scale, Some(&out_path))?;
            rendered_pages.push(meta);
            if attach {
                let preview = self.prepare_inline_preview(&out_path, DEFAULT_PREVIEW_MAX_DIM)?;
                model_media.push(json!(self.rel_display(&preview)));
            }
            rendered_images.push(dyn_img);
        } else {
            let out_dir = request
                .get("output_dir")
                .and_then(Value::as_str)
                .map(|raw| self.resolve_confined_write(raw))
                .transpose()?;
            if let Some(dir) = &out_dir {
                std::fs::create_dir_all(dir)?;
            }
            for (idx, page) in layout.pages.iter().enumerate() {
                let out_path = out_dir
                    .as_ref()
                    .map(|dir| dir.join(format!("page-{:03}.png", idx + 1)));
                let (meta, dyn_img) =
                    render_word_page(&session.doc, page, idx, scale, out_path.as_deref())?;
                rendered_pages.push(meta);
                rendered_images.push(dyn_img);
            }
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
            "input": input_raw,
            "page_count": page_count,
            "rendered_pages": rendered_pages,
            "gallery": gallery_info,
            "model_media": model_media,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0
        }))
    }

    fn action_build(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let password = request.get("password").and_then(Value::as_str);

        let mut session = if let Some(open_raw) = request.get("open").and_then(Value::as_str) {
            self.open_session(open_raw, password)?
        } else if let Some(md) = request.get("markdown").and_then(Value::as_str) {
            let doc = wordcraft_engine::io::open_bytes("document.md", md.as_bytes())
                .map_err(|e| eyre!("failed to parse inline markdown: {e}"))?;
            Session::new(doc)
        } else if let Some(html) = request.get("html").and_then(Value::as_str) {
            let doc = wordcraft_engine::io::open_bytes("document.html", html.as_bytes())
                .map_err(|e| eyre!("failed to parse inline html: {e}"))?;
            Session::new(doc)
        } else {
            let mut s = Session::new(Document::new());
            if let Some(tpl) = request.get("template").and_then(Value::as_str) {
                s.run("file.new", &json!({ "template": tpl }))
                    .map_err(|e| eyre!("file.new template `{tpl}` failed: {e}"))?;
            }
            s
        };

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
            match session.run(cmd, &params) {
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

        let export_opts = wordcraft_engine::io::ExportOptions {
            markup: request
                .get("markup")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            comments: request
                .get("comments")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ..Default::default()
        };

        let mut exports = serde_json::Map::new();
        for (key, label) in [
            ("save", "document"),
            ("export_pdf", "pdf"),
            ("export_html", "html"),
            ("export_markdown", "markdown"),
            ("export_rtf", "rtf"),
            ("export_odt", "odt"),
            ("export_txt", "txt"),
        ] {
            if let Some(raw) = request.get(key).and_then(Value::as_str) {
                let out_path = self.resolve_confined_write(raw)?;
                let bytes = wordcraft_engine::io::save_bytes_opts(
                    &out_path.to_string_lossy(),
                    &session.doc,
                    &export_opts,
                )
                .map_err(|e| eyre!("{key} `{raw}` failed: {e}"))?;
                std::fs::write(&out_path, &bytes)?;
                exports.insert(
                    label.into(),
                    json!({
                        "path": self.rel_display(&out_path),
                        "bytes": bytes.len()
                    }),
                );
            }
        }

        let layout = session.layout();
        let page_count = layout.pages.len();
        let scale = request
            .get("scale")
            .and_then(Value::as_f64)
            .map(|s| s as f32)
            .unwrap_or(DEFAULT_SCALE)
            .clamp(0.25, 4.0);
        let want_gallery = request.get("gallery").and_then(Value::as_str);
        let render_dir = request
            .get("render_dir")
            .and_then(Value::as_str)
            .map(|raw| self.resolve_confined_write(raw))
            .transpose()?;

        let mut rendered_pages = Vec::new();
        let mut rendered_images = Vec::new();
        if render_dir.is_some() || want_gallery.is_some() {
            if let Some(dir) = &render_dir {
                std::fs::create_dir_all(dir)?;
            }
            for (idx, page) in layout.pages.iter().enumerate() {
                let out_path = render_dir
                    .as_ref()
                    .map(|dir| dir.join(format!("page-{:03}.png", idx + 1)));
                let (meta, dyn_img) =
                    render_word_page(&session.doc, page, idx, scale, out_path.as_deref())?;
                rendered_pages.push(meta);
                rendered_images.push(dyn_img);
            }
        }

        let mut model_media = Vec::new();
        let gallery_info = if let Some(gal_raw) = want_gallery {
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
            let attach = request
                .get("attach_media")
                .and_then(Value::as_bool)
                .unwrap_or(true);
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

        let inspect = session
            .run("document.inspect", &json!({ "text": false }))
            .unwrap_or_else(|_| json!({}));

        let mut out = json!({
            "tool_success": failed.is_none(),
            "completed": results.len(),
            "total_steps": total_steps,
            "page_count": page_count,
            "exports": exports,
            "inspect": inspect,
            "rendered_pages": rendered_pages,
            "gallery": gallery_info,
            "model_media": model_media,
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

    fn temp_preview_path(&self, filename: &str) -> Result<PathBuf> {
        let dir = self.canon_workspace.join(".wordcraft_tmp");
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

fn render_word_page(
    doc: &Document,
    page: &wordcraft_engine::layout::Page,
    page_index: usize,
    scale: f32,
    out_path: Option<&Path>,
) -> Result<(Value, DynamicImage)> {
    let rendered = wordcraft_render::render_page(doc, page, scale, &RenderOptions::default());
    let straight = rendered.to_straight();
    let rgba = RgbaImage::from_raw(rendered.width, rendered.height, straight).ok_or_else(|| {
        eyre!(
            "failed to wrap rendered WordCraft page {} pixels",
            page_index + 1
        )
    })?;
    let dyn_img = DynamicImage::ImageRgba8(rgba);

    let mut bytes_written = None;
    if let Some(out) = out_path {
        let png = rendered.to_png();
        if png.is_empty() {
            bail!(
                "WordCraft PNG encode produced empty buffer for page {}",
                page_index + 1
            );
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out, &png)?;
        bytes_written = Some(png.len());
    }

    Ok((
        json!({
            "page": page_index + 1,
            "width": rendered.width,
            "height": rendered.height,
            "path": out_path.map(|p| p.to_string_lossy().to_string()),
            "bytes": bytes_written
        }),
        dyn_img,
    ))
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
        "engine": "wordcraft",
        "engine_version": ENGINE_VERSION,
        "actions": [
            "help — show this overview",
            "doctor — inspect WordCraft runtime capabilities and supported formats",
            "commands — search WordCraft's command catalog (`filter`)",
            "describe — inspect parameters of one WordCraft command (`command`)",
            "inspect — open a document and return page count, layout summary, structure, and plain text (`path`)",
            "convert — convert between .docx, .doc, .odt, .rtf, .md, .html, .tex, .txt, and .pdf (`input`, `output`)",
            "render — render page PNGs and optional contact-sheet gallery with inline MCP preview (`input`, `page`/`output_dir`, `gallery`)",
            "build — author/edit a Word document from `markdown`/`html`/`open`/`template` + `steps`, export `.docx`/`.pdf`/`.html`/`.md`, and visually preview via `gallery`"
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
            "octos-wordcraft-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn build_from_markdown_exports_docx_pdf_and_renders_contact_sheet() {
        let ws = temp_workspace("roundtrip");
        let mut ctx = Context::new(&ws).unwrap();

        let doc = ctx
            .execute_top_level(json!({ "action": "doctor" }))
            .unwrap();
        assert_eq!(doc["tool_success"], true);
        assert_eq!(doc["engine"], "wordcraft");
        assert!(doc["command_count"].as_u64().unwrap() > 100);

        let built = ctx
            .execute_top_level(json!({
                "action": "build",
                "markdown": "# Quarterly Business Review\n\nRevenue grew **42%** YoY across all regions.\n\n| Region | Revenue | Growth |\n| --- | ---: | ---: |\n| North America | $4.2M | +38% |\n| APAC | $3.1M | +51% |\n",
                "save": "out/qbr.docx",
                "export_pdf": "out/qbr.pdf",
                "gallery": "out/qbr-gallery.jpg"
            }))
            .unwrap();
        assert_eq!(built["tool_success"], true);
        assert!(built["page_count"].as_u64().unwrap() >= 1);
        assert!(ws.join("out/qbr.docx").is_file());
        assert!(ws.join("out/qbr.pdf").is_file());
        assert!(ws.join("out/qbr-gallery.jpg").is_file());
        assert!(!built["model_media"].as_array().unwrap().is_empty());

        // Re-open the generated DOCX and verify text extraction & conversion to Markdown.
        let inspected = ctx
            .execute_top_level(json!({
                "action": "inspect",
                "path": "out/qbr.docx"
            }))
            .unwrap();
        let text = inspected["text"].as_str().unwrap_or("");
        assert!(text.contains("Quarterly Business Review"), "{text}");
        assert!(text.contains("North America"), "{text}");

        let converted = ctx
            .execute_top_level(json!({
                "action": "convert",
                "input": "out/qbr.docx",
                "output": "out/qbr.html"
            }))
            .unwrap();
        assert_eq!(converted["tool_success"], true);
        assert!(ws.join("out/qbr.html").is_file());

        // Verify workspace path confinement blocks escapes.
        let escape = ctx.execute_top_level(json!({
            "action": "inspect",
            "path": "../outside.docx"
        }));
        assert!(escape.is_err());

        let _ = std::fs::remove_dir_all(&ws);
    }
}
