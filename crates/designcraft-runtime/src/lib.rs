//! Headless pure-Rust DesignCraft editorial & print publishing runtime for `octos-office`.
//!
//! Wraps `designcraft-engine`, `designcraft-render`, and `designcraft-pdf` directly in-process
//! with workspace path confinement (`AutomationRoots`), automatic overset/preflight/font/bounds
//! audits, and pure-Rust contact-sheet (`review_sheet`) & cropped page (`inspect`) image previews.

use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use designcraft_engine::Session;
use designcraft_engine::file_access::{self, AutomationRoots};
use designcraft_engine::script::Step;
use designcraft_render::{RenderOptions, Renderer};
use eyre::{Result, bail, eyre};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImage, GenericImageView, Rgb, RgbImage};
use serde_json::{Value, json};

const ENGINE_VERSION: &str = "0.23.0";
const DEFAULT_SCALE: f64 = 1.6;
const DEFAULT_MIN_PPI: f64 = 100.0;
const DEFAULT_PREVIEW_MAX_DIM: u32 = 1600;
const MAX_INLINE_PREVIEW_BYTES: usize = 4 * 1024 * 1024;
const PROBE_FONTS: &[(&str, &str)] = &[
    ("Source Han Serif SC", "Regular"),
    ("Source Han Serif SC", "Bold"),
    ("Source Han Sans SC", "Regular"),
    ("Source Han Sans SC", "Bold"),
    ("Songti SC", "Regular"),
    ("Songti SC", "Bold"),
    ("Songti SC", "Black"),
    ("PingFang SC", "Regular"),
    ("PingFang SC", "Semibold"),
    ("Georgia", "Bold"),
    ("Source Serif 4", "Regular"),
    ("Inter", "Regular"),
];

pub struct Context {
    workspace: PathBuf,
    canon_workspace: PathBuf,
    roots: Arc<AutomationRoots>,
}

impl Context {
    pub fn new(workspace: &Path) -> Result<Self> {
        std::fs::create_dir_all(workspace)?;
        let canon_workspace = workspace.canonicalize()?;
        let roots =
            AutomationRoots::new(&[canon_workspace.as_path()], &[canon_workspace.as_path()])
                .map_err(|e| eyre!("failed to initialize DesignCraft automation roots: {e}"))?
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
            "build" => self.action_build(&request),
            "render" => self.action_render(&request),
            "validate_pdf" => self.action_validate_pdf(&request),
            "review_sheet" => self.action_review_sheet(&request),
            "inspect" => self.action_inspect(&request),
            other => bail!(
                "unknown designcraft_tool action `{other}` (expected one of: help, doctor, commands, describe, build, render, validate_pdf, review_sheet, inspect)"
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
                // Normalize lexically first to ensure `..` cannot sneak outside missing dirs.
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

    fn action_doctor(&self) -> Result<Value> {
        let mut session = Session::new();
        let command_count = session.commands().len();

        // Probe exact availability of common CJK and editorial Latin fonts in this runtime.
        let _ = session.execute(
            "file.new",
            &json!({ "width": 612.0, "height": 792.0, "pages": 1, "intent": "print", "units": "points" }),
        );
        let mut exact_fonts = Vec::new();
        let mut missing_fonts = Vec::new();
        for (idx, (family, style)) in PROBE_FONTS.iter().enumerate() {
            let y0 = 20.0 + (idx as f64) * 24.0;
            if let Ok(frame) = session.execute(
                "frame.create",
                &json!({ "spread": 0, "rect": [20.0, y0, 300.0, y0 + 20.0], "content": "text", "text": "测试 Test" }),
            ) && let Some(story) = frame.get("story").cloned()
            {
                let _ = session.execute(
                    "text.select",
                    &json!({ "story": story, "anchor": 0, "focus": "测试 Test".len() }),
                );
                let _ = session.execute(
                    "type.char",
                    &json!({ "attrs": { "fontFamily": family, "fontStyle": style, "size": 10.0 } }),
                );
            }
        }
        if let Ok(Value::Array(list)) = session.execute("font.list", &json!({})) {
            for f in list {
                let family = f.get("family").and_then(Value::as_str).unwrap_or("");
                let style = f.get("style").and_then(Value::as_str).unwrap_or("");
                let is_exact = f.get("matchStatus").and_then(Value::as_str) == Some("exact")
                    && f.get("missing").and_then(Value::as_bool) == Some(false)
                    && f.get("styleMissing").and_then(Value::as_bool) != Some(true);
                let entry = json!({
                    "family": family,
                    "style": style,
                    "matchStatus": f.get("matchStatus"),
                    "missing": f.get("missing"),
                    "source": f.get("source"),
                });
                if is_exact {
                    exact_fonts.push(entry);
                } else {
                    missing_fonts.push(entry);
                }
            }
        }

        Ok(json!({
            "tool_success": true,
            "runtime": "rust",
            "engine": "designcraft",
            "engine_version": ENGINE_VERSION,
            "python_required": false,
            "libreoffice_required": false,
            "external_cli_required": false,
            "command_count": command_count,
            "workspace": self.canon_workspace.to_string_lossy(),
            "craft_fonts_dir": std::env::var("CRAFT_FONTS_DIR").ok(),
            "probed_fonts": {
                "exact": exact_fonts,
                "missing_or_fallback": missing_fonts,
            },
            "presets": {
                "nyt_broadsheet": { "width_pt": 864.0, "height_pt": 1440.0, "margins_pt": 32.0, "columns": 6, "gutter_pt": 12.0 },
                "tabloid": { "width_pt": 792.0, "height_pt": 1224.0, "margins_pt": 30.0, "columns": 5, "gutter_pt": 12.0 },
                "a4_magazine": { "width_pt": 595.28, "height_pt": 841.89, "margins_pt": 36.0, "columns": 3, "gutter_pt": 12.0 }
            }
        }))
    }

    fn action_commands(&self, request: &Value) -> Result<Value> {
        let session = Session::new();
        let filter = request
            .get("filter")
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        let all = serde_json::to_value(session.commands())?;
        let commands: Vec<Value> = all
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|c| {
                filter
                    .as_ref()
                    .is_none_or(|f| c.to_string().to_lowercase().contains(f.as_str()))
            })
            .collect();
        Ok(json!({
            "tool_success": true,
            "count": commands.len(),
            "commands": commands,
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
        let all = serde_json::to_value(session.commands())?;
        let arr = all.as_array().cloned().unwrap_or_default();
        if let Some(mut found) = arr.iter().find(|c| c["id"] == id).cloned() {
            if let Some(obj) = found.as_object_mut() {
                obj.remove("enabled");
                obj.remove("disabled_reason");
            }
            Ok(json!({
                "tool_success": true,
                "command": found,
            }))
        } else {
            let prefix = id.split('.').next().unwrap_or("");
            let similar: Vec<String> = arr
                .iter()
                .filter_map(|c| c["id"].as_str())
                .filter(|cid| cid.split('.').next() == Some(prefix))
                .map(str::to_string)
                .collect();
            bail!(
                "no DesignCraft command `{id}`{}",
                if similar.is_empty() {
                    String::new()
                } else {
                    format!(" (similar: {})", similar.join(", "))
                }
            )
        }
    }

    fn action_build(&self, request: &Value) -> Result<Value> {
        let t0 = Instant::now();
        let mut session = Session::new();

        // Optional existing document to open before applying script steps.
        if let Some(open_raw) = request.get("open").and_then(Value::as_str) {
            let open_path = self.resolve_confined_read(open_raw)?;
            let cmd = if open_path
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|e| e.eq_ignore_ascii_case("idml"))
            {
                "file.openIdml"
            } else {
                "file.open"
            };
            session
                .execute(cmd, &json!({ "path": open_path.to_string_lossy() }))
                .map_err(|e| eyre!("failed to open `{open_raw}`: {e}"))?;
        }

        let steps = self.load_steps(request)?;
        let total_steps = steps.len();
        let keep_going = request
            .get("keep_going")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let report = if keep_going {
            let mut results: Vec<Value> = Vec::with_capacity(steps.len());
            let mut failed: Option<(usize, String, String)> = None;
            for (idx, st) in steps.iter().enumerate() {
                let res = designcraft_engine::script::resolve(&st.params, &results)
                    .and_then(|p| self.exec_step(&mut session, &st.command, &p));
                results.push(res.unwrap_or_else(|e| {
                    failed.get_or_insert_with(|| (idx, st.command.clone(), e.clone()));
                    json!({ "error": e, "command": st.command })
                }));
            }
            designcraft_engine::script::Report { results, failed }
        } else {
            designcraft_engine::script::run(&steps, |id, p| self.exec_step(&mut session, id, &p))
        };

        let completed = report.results.len();
        if let Some((index, command, message)) = report.failed {
            return Ok(json!({
                "tool_success": false,
                "completed": completed,
                "total_steps": total_steps,
                "failedIndex": index,
                "failedCommand": command,
                "error": message,
                "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0,
            }));
        }

        // Exports (only run when script succeeded).
        let mut exports = serde_json::Map::new();
        if let Some(save_raw) = request.get("save").and_then(Value::as_str) {
            let out = self.resolve_confined_write(save_raw)?;
            let r = session
                .execute("file.saveAs", &json!({ "path": out.to_string_lossy() }))
                .map_err(|e| eyre!("save `{save_raw}` failed: {e}"))?;
            let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            exports.insert(
                "designcraft".into(),
                json!({ "path": self.rel_display(&out), "bytes": bytes, "result": r }),
            );
        }

        let mut exported_pdf_path: Option<PathBuf> = None;
        let pdf_standard = request
            .get("pdf_standard")
            .and_then(Value::as_str)
            .unwrap_or("x4");
        if let Some(pdf_raw) = request.get("export_pdf").and_then(Value::as_str) {
            let out = self.resolve_confined_write(pdf_raw)?;
            let mut pdf_params = json!({ "path": out.to_string_lossy() });
            if pdf_standard != "none" {
                pdf_params["standard"] = json!(pdf_standard);
            }
            let r = session
                .execute("file.exportPdf", &pdf_params)
                .map_err(|e| eyre!("export_pdf `{pdf_raw}` failed: {e}"))?;
            let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            exports.insert(
                "pdf".into(),
                json!({ "path": self.rel_display(&out), "bytes": bytes, "standard": pdf_standard, "pages": r.get("pages"), "warnings": r.get("warnings") }),
            );
            exported_pdf_path = Some(out);
        }

        for (key, cmd_id, label) in [
            ("export_idml", "file.exportIdml", "idml"),
            ("export_epub", "file.exportEpub", "epub"),
            ("export_html", "file.exportHtml", "html"),
            ("export_pptx", "file.exportPptx", "pptx"),
        ] {
            if let Some(raw) = request.get(key).and_then(Value::as_str) {
                let out = self.resolve_confined_write(raw)?;
                let r = session
                    .execute(cmd_id, &json!({ "path": out.to_string_lossy() }))
                    .map_err(|e| eyre!("{key} `{raw}` failed: {e}"))?;
                let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                exports.insert(
                    label.into(),
                    json!({ "path": self.rel_display(&out), "bytes": bytes, "warnings": r.get("warnings") }),
                );
            }
        }

        // Built-in comprehensive machine audits on the live document.
        let min_ppi = request
            .get("min_ppi")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_MIN_PPI);
        let audit = self.audit_session(&mut session, min_ppi)?;

        // Optional PDF/X validation on exported PDF (when exported with an x4/x1a standard).
        let do_validate_pdf = request
            .get("validate_pdf")
            .and_then(Value::as_bool)
            .unwrap_or(matches!(pdf_standard, "x4" | "x1a"));
        let pdf_validation = if do_validate_pdf && let Some(pdf_path) = &exported_pdf_path {
            Some(validate_pdf_bytes(
                &std::fs::read(pdf_path)?,
                &self.rel_display(pdf_path),
                None,
            ))
        } else {
            None
        };

        // Optional full-page rendering and/or pure-Rust contact-sheet gallery.
        let scale = request
            .get("scale")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_SCALE);
        let mut rendered_pages = Vec::new();
        let mut rendered_images: Vec<DynamicImage> = Vec::new();
        let want_gallery = request.get("gallery").and_then(Value::as_str);

        if let Some(render_dir_raw) = request.get("render_dir").and_then(Value::as_str) {
            let dir = self.resolve_confined_write(render_dir_raw)?;
            std::fs::create_dir_all(&dir)?;
            let page_count = session.doc().map_err(|e| eyre!("{e}"))?.doc.page_count();
            for p in 0..page_count {
                let out = dir.join(format!("page-{:03}.png", p + 1));
                let (meta, dyn_img) = self.render_page_from_session(
                    &session,
                    p,
                    scale,
                    Some(&out),
                    want_gallery.is_some(),
                )?;
                rendered_pages.push(meta);
                if let Some(im) = dyn_img {
                    rendered_images.push(im);
                }
            }
        } else if want_gallery.is_some() {
            let page_count = session.doc().map_err(|e| eyre!("{e}"))?.doc.page_count();
            for p in 0..page_count {
                let (meta, dyn_img) =
                    self.render_page_from_session(&session, p, scale, None, true)?;
                rendered_pages.push(meta);
                if let Some(im) = dyn_img {
                    rendered_images.push(im);
                }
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
                .unwrap_or(900) as u32;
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
                "bytes": gbytes,
            }))
        } else {
            None
        };

        let mut out = json!({
            "tool_success": true,
            "completed": completed,
            "total_steps": total_steps,
            "failedIndex": Value::Null,
            "exports": exports,
            "audit": audit,
            "pdf_validation": pdf_validation,
            "rendered_pages": rendered_pages,
            "gallery": gallery_info,
            "model_media": model_media,
            "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0,
        });
        if request
            .get("include_results")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            out["results"] = Value::Array(report.results);
        }
        Ok(out)
    }

    fn exec_step(
        &self,
        session: &mut Session,
        id: &str,
        params: &Value,
    ) -> std::result::Result<Value, String> {
        designcraft_engine::check_params(id, params).map_err(|e| e.to_string())?;
        session.execute(id, params).map_err(|e| e.to_string())
    }

    fn load_steps(&self, request: &Value) -> Result<Vec<Step>> {
        if let Some(path_raw) = request.get("script_path").and_then(Value::as_str) {
            let p = self.resolve_confined_read(path_raw)?;
            let text = std::fs::read_to_string(&p)
                .map_err(|e| eyre!("failed to read script `{path_raw}`: {e}"))?;
            return designcraft_engine::script::parse(&text)
                .map_err(|e| eyre!("script parse error in `{path_raw}`: {e}"));
        }
        if let Some(inline) = request.get("script").and_then(Value::as_str) {
            return designcraft_engine::script::parse(inline)
                .map_err(|e| eyre!("inline script parse error: {e}"));
        }
        if let Some(steps_val) = request.get("steps") {
            let serialized = serde_json::to_string(steps_val)?;
            return designcraft_engine::script::parse(&serialized)
                .map_err(|e| eyre!("steps parse error: {e}"));
        }
        bail!("`build` requires one of `script_path`, `script`, or `steps`")
    }

    fn audit_session(&self, session: &mut Session, min_ppi: f64) -> Result<Value> {
        let inspect = session
            .execute("document.inspect", &json!({}))
            .map_err(|e| eyre!("document.inspect failed: {e}"))?;

        let page_count = inspect
            .get("pageCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let mut out_of_bounds = Vec::new();

        if let Some(spreads) = inspect.get("spreads").and_then(Value::as_array) {
            for (si, spread) in spreads.iter().enumerate() {
                let mut max_x = 0.0_f64;
                let mut max_y = 0.0_f64;
                if let Some(pages) = spread.get("pages").and_then(Value::as_array) {
                    for pg in pages {
                        if let Some(b) = pg.get("bounds").and_then(Value::as_array)
                            && b.len() == 4
                        {
                            max_x = max_x.max(b[2].as_f64().unwrap_or(0.0));
                            max_y = max_y.max(b[3].as_f64().unwrap_or(0.0));
                        }
                    }
                }
                if let Some(items) = spread.get("items").and_then(Value::as_array) {
                    for item in items {
                        if max_x > 0.0
                            && let Some(b) = item.get("bounds").and_then(Value::as_array)
                            && b.len() == 4
                        {
                            let x1 = b[2].as_f64().unwrap_or(0.0);
                            let y1 = b[3].as_f64().unwrap_or(0.0);
                            if x1 > max_x + 1.0 || y1 > max_y + 1.0 {
                                out_of_bounds.push(json!({
                                    "spread": si,
                                    "id": item.get("id"),
                                    "kind": item.get("kind"),
                                    "bounds": b,
                                    "page_max": [max_x, max_y],
                                }));
                            }
                        }
                    }
                }
            }
        }

        let stories_arr = inspect
            .get("stories")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut oversets = Vec::new();
        for st in &stories_arr {
            if st.get("overset").and_then(Value::as_bool) == Some(true) {
                let sid = st.get("id").and_then(Value::as_u64).unwrap_or(0);
                let detail = session.execute("story.get", &json!({ "story": sid })).ok();
                oversets.push(json!({
                    "story": sid,
                    "frames": st.get("frames"),
                    "overset": detail.as_ref().and_then(|d| d.get("overset")).cloned(),
                    "oversetChars": detail.as_ref().and_then(|d| d.get("oversetChars")).cloned(),
                    "lines": st.get("lines"),
                    "preview": st.get("preview"),
                }));
            }
        }

        let preflight = session
            .execute("preflight.run", &json!({ "minPpi": min_ppi }))
            .map_err(|e| eyre!("preflight.run failed: {e}"))?;

        let font_list = session
            .execute("font.list", &json!({}))
            .map_err(|e| eyre!("font.list failed: {e}"))?;
        let fonts_arr = font_list.as_array().cloned().unwrap_or_default();
        let mut exact_count = 0usize;
        let mut missing_fonts = Vec::new();
        let mut total_chars = 0u64;
        for f in &fonts_arr {
            total_chars += f.get("characters").and_then(Value::as_u64).unwrap_or(0);
            let is_exact = f.get("matchStatus").and_then(Value::as_str) == Some("exact")
                && f.get("missing").and_then(Value::as_bool) == Some(false)
                && f.get("styleMissing").and_then(Value::as_bool) != Some(true);
            if is_exact {
                exact_count += 1;
            } else {
                missing_fonts.push(f.clone());
            }
        }

        Ok(json!({
            "pages": page_count,
            "stories": {
                "total": stories_arr.len(),
                "overset_count": oversets.len(),
                "oversets": oversets,
            },
            "preflight": preflight,
            "fonts": {
                "total": fonts_arr.len(),
                "exact": exact_count,
                "missing_count": missing_fonts.len(),
                "missing": missing_fonts,
                "total_chars": total_chars,
                "list": fonts_arr,
            },
            "bounds": {
                "out_of_bounds_count": out_of_bounds.len(),
                "out_of_bounds": out_of_bounds,
            }
        }))
    }

    fn render_page_from_session(
        &self,
        session: &Session,
        page_index: usize,
        scale: f64,
        write_path: Option<&Path>,
        keep_dynamic: bool,
    ) -> Result<(Value, Option<DynamicImage>)> {
        let st = session.doc().map_err(|e| eyre!("{e}"))?;
        let mut renderer = Renderer::new();
        let t = Instant::now();
        let opts = RenderOptions {
            printing_only: true,
            ..Default::default()
        };
        let rendered = renderer
            .render_page(&st.doc, &session.cache, page_index, scale, true, &opts)
            .ok_or_else(|| eyre!("no such page index {page_index}"))?;
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let png_bytes = rendered.to_png();
        if png_bytes.is_empty() {
            bail!("rendered empty PNG for page {}", page_index + 1);
        }

        let mut written_rel = None;
        if let Some(out) = write_path {
            let is_jpeg = out
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
            let bytes = if is_jpeg {
                rendered.to_jpeg(90)
            } else {
                png_bytes.clone()
            };
            std::fs::write(out, &bytes)?;
            written_rel = Some(self.rel_display(out));
        }

        let dyn_img = if keep_dynamic {
            Some(image::load_from_memory(&png_bytes)?)
        } else {
            None
        };

        Ok((
            json!({
                "page": page_index + 1,
                "path": written_rel,
                "width": rendered.width,
                "height": rendered.height,
                "glyphs": renderer.stats.glyphs,
                "ms": ms,
            }),
            dyn_img,
        ))
    }

    fn action_render(&self, request: &Value) -> Result<Value> {
        let input_raw = request
            .get("input")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`render` requires `input` (.designcraft path)"))?;
        let input_path = self.resolve_confined_read(input_raw)?;
        let scale = request
            .get("scale")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_SCALE);

        let mut session = Session::new();
        session
            .execute(
                "file.open",
                &json!({ "path": input_path.to_string_lossy() }),
            )
            .map_err(|e| eyre!("failed to open `{input_raw}`: {e}"))?;
        let page_count = session.doc().map_err(|e| eyre!("{e}"))?.doc.page_count();

        let mut pages = Vec::new();
        let mut model_media = Vec::new();

        if let Some(dir_raw) = request.get("output_dir").and_then(Value::as_str) {
            let dir = self.resolve_confined_write(dir_raw)?;
            std::fs::create_dir_all(&dir)?;
            for p in 0..page_count {
                let out = dir.join(format!("page-{:03}.png", p + 1));
                let (meta, _) =
                    self.render_page_from_session(&session, p, scale, Some(&out), false)?;
                pages.push(meta);
            }
        } else {
            let page_1 = request.get("page").and_then(Value::as_u64).unwrap_or(1) as usize;
            if page_1 == 0 || page_1 > page_count {
                bail!("page {page_1} out of range (1..={page_count})");
            }
            let out_raw = request
                .get("output")
                .and_then(Value::as_str)
                .ok_or_else(|| eyre!("`render` requires `output` or `output_dir`"))?;
            let out = self.resolve_confined_write(out_raw)?;
            let (meta, _) =
                self.render_page_from_session(&session, page_1 - 1, scale, Some(&out), false)?;
            pages.push(meta);
            if request
                .get("attach_media")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let preview = self.prepare_inline_preview(&out, DEFAULT_PREVIEW_MAX_DIM)?;
                model_media.push(json!(self.rel_display(&preview)));
            }
        }

        Ok(json!({
            "tool_success": true,
            "page_count": page_count,
            "pages": pages,
            "model_media": model_media,
        }))
    }

    fn action_validate_pdf(&self, request: &Value) -> Result<Value> {
        let path_raw = request
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`validate_pdf` requires `path`"))?;
        let path = self.resolve_confined_read(path_raw)?;
        let bytes = std::fs::read(&path)?;
        let std_override = request.get("standard").and_then(Value::as_str);
        let report = validate_pdf_bytes(&bytes, &self.rel_display(&path), std_override);
        let valid = report["valid"].as_bool().unwrap_or(false);
        Ok(json!({
            "tool_success": valid,
            "validation": report,
        }))
    }

    fn action_review_sheet(&self, request: &Value) -> Result<Value> {
        let out_raw = request
            .get("output")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("`review_sheet` requires `output` (.jpg path)"))?;
        let out_path = self.resolve_confined_write(out_raw)?;
        let cols = request.get("columns").and_then(Value::as_u64).unwrap_or(3) as usize;
        let tile_w = request
            .get("tile_width")
            .and_then(Value::as_u64)
            .unwrap_or(960) as u32;

        let mut imgs: Vec<DynamicImage> = Vec::new();
        if let Some(list) = request.get("inputs").and_then(Value::as_array) {
            for item in list {
                let raw = item
                    .as_str()
                    .ok_or_else(|| eyre!("`inputs` entries must be strings"))?;
                let p = self.resolve_confined_read(raw)?;
                imgs.push(image::open(&p).map_err(|e| eyre!("failed to open `{raw}`: {e}"))?);
            }
        } else if let Some(doc_raw) = request.get("input").and_then(Value::as_str) {
            let doc_path = self.resolve_confined_read(doc_raw)?;
            let scale = request.get("scale").and_then(Value::as_f64).unwrap_or(1.4);
            let mut session = Session::new();
            session
                .execute("file.open", &json!({ "path": doc_path.to_string_lossy() }))
                .map_err(|e| eyre!("failed to open `{doc_raw}`: {e}"))?;
            let n = session.doc().map_err(|e| eyre!("{e}"))?.doc.page_count();
            for p in 0..n {
                let (_, dyn_img) = self.render_page_from_session(&session, p, scale, None, true)?;
                if let Some(im) = dyn_img {
                    imgs.push(im);
                }
            }
        } else {
            bail!("`review_sheet` requires `inputs` (image paths) or `input` (.designcraft path)");
        }

        if imgs.is_empty() {
            bail!("no pages or images supplied to `review_sheet`");
        }

        let (gw, gh, gbytes) = compose_contact_sheet_images(&imgs, &out_path, cols, tile_w)?;
        let attach = request
            .get("attach_media")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut model_media = Vec::new();
        if attach {
            let max_dim = request
                .get("max_dim")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_PREVIEW_MAX_DIM as u64) as u32;
            let preview = self.prepare_inline_preview(&out_path, max_dim)?;
            model_media.push(json!(self.rel_display(&preview)));
        }

        Ok(json!({
            "tool_success": true,
            "output": self.rel_display(&out_path),
            "count": imgs.len(),
            "width": gw,
            "height": gh,
            "bytes": gbytes,
            "model_media": model_media,
        }))
    }

    fn action_inspect(&self, request: &Value) -> Result<Value> {
        let img = if let Some(path_raw) = request.get("path").and_then(Value::as_str) {
            let p = self.resolve_confined_read(path_raw)?;
            image::open(&p).map_err(|e| eyre!("failed to open `{path_raw}`: {e}"))?
        } else if let Some(doc_raw) = request.get("input").and_then(Value::as_str) {
            let doc_path = self.resolve_confined_read(doc_raw)?;
            let page_1 = request.get("page").and_then(Value::as_u64).unwrap_or(1) as usize;
            let scale = request
                .get("scale")
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_SCALE);
            let mut session = Session::new();
            session
                .execute("file.open", &json!({ "path": doc_path.to_string_lossy() }))
                .map_err(|e| eyre!("failed to open `{doc_raw}`: {e}"))?;
            let n = session.doc().map_err(|e| eyre!("{e}"))?.doc.page_count();
            if page_1 == 0 || page_1 > n {
                bail!("page {page_1} out of range (1..={n})");
            }
            let (_, dyn_img) =
                self.render_page_from_session(&session, page_1 - 1, scale, None, true)?;
            dyn_img.ok_or_else(|| eyre!("failed to decode rendered page"))?
        } else {
            bail!("`inspect` requires `path` (image) or `input` (.designcraft)");
        };

        let (orig_w, orig_h) = img.dimensions();
        let cropped = if let Some(arr) = request.get("crop").and_then(Value::as_array) {
            if arr.len() != 4 {
                bail!("`crop` must be [x0, y0, x1, y1] normalized in 0..1");
            }
            let x0 = arr[0].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
            let y0 = arr[1].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
            let x1 = arr[2].as_f64().unwrap_or(1.0).clamp(0.0, 1.0);
            let y1 = arr[3].as_f64().unwrap_or(1.0).clamp(0.0, 1.0);
            if x1 <= x0 || y1 <= y0 {
                bail!("invalid crop box [{x0}, {y0}, {x1}, {y1}]");
            }
            let px0 = (x0 * f64::from(orig_w)).floor() as u32;
            let py0 = (y0 * f64::from(orig_h)).floor() as u32;
            let pw = (((x1 - x0) * f64::from(orig_w)).ceil() as u32)
                .max(1)
                .min(orig_w - px0);
            let ph = (((y1 - y0) * f64::from(orig_h)).ceil() as u32)
                .max(1)
                .min(orig_h - py0);
            img.crop_imm(px0, py0, pw, ph)
        } else {
            img
        };

        let max_dim = request
            .get("max_dim")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_PREVIEW_MAX_DIM as u64) as u32;
        let resized = resize_to_max_dim(&cropped, max_dim);
        let (view_w, view_h) = resized.dimensions();

        let out_path = if let Some(out_raw) = request.get("output").and_then(Value::as_str) {
            self.resolve_confined_write(out_raw)?
        } else {
            let preview_dir = self.canon_workspace.join(".octos/designcraft-previews");
            std::fs::create_dir_all(&preview_dir)?;
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            preview_dir.join(format!("inspect-{stamp}.jpg"))
        };
        let bytes = encode_compact_jpeg(&resized, 86)?;
        std::fs::write(&out_path, &bytes)?;

        let attach = request
            .get("attach_media")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let model_media = if attach {
            vec![json!(self.rel_display(&out_path))]
        } else {
            Vec::new()
        };

        Ok(json!({
            "tool_success": true,
            "output": self.rel_display(&out_path),
            "orig_size": [orig_w, orig_h],
            "view_size": [view_w, view_h],
            "bytes": bytes.len(),
            "model_media": model_media,
        }))
    }

    fn prepare_inline_preview(&self, source_path: &Path, max_dim: u32) -> Result<PathBuf> {
        let meta = std::fs::metadata(source_path)?;
        let is_jpeg = source_path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
        if is_jpeg && meta.len() as usize <= MAX_INLINE_PREVIEW_BYTES {
            let img = image::open(source_path)?;
            if img.width().max(img.height()) <= max_dim {
                return Ok(source_path.to_path_buf());
            }
        }
        let img = image::open(source_path)?;
        let resized = resize_to_max_dim(&img, max_dim);
        let bytes = encode_compact_jpeg(&resized, 84)?;
        let preview_dir = self.canon_workspace.join(".octos/designcraft-previews");
        std::fs::create_dir_all(&preview_dir)?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let out = preview_dir.join(format!("preview-{stamp}.jpg"));
        std::fs::write(&out, &bytes)?;
        Ok(out)
    }
}

fn validate_pdf_bytes(bytes: &[u8], display_path: &str, std_override: Option<&str>) -> Value {
    let standard = match std_override {
        Some("x4") => Ok(designcraft_pdf::Standard::PdfX4),
        Some("x1a") => Ok(designcraft_pdf::Standard::PdfX1a),
        Some(other) => Err(format!(
            "unknown PDF/X standard `{other}` (use `x4` or `x1a`)"
        )),
        None => match designcraft_pdf::pdfx_version(bytes) {
            Ok(Some(v)) if v == "PDF/X-1:2003" => Ok(designcraft_pdf::Standard::PdfX1a),
            Ok(Some(v)) if v == "PDF/X-4" => Ok(designcraft_pdf::Standard::PdfX4),
            Ok(Some(v)) => Err(format!("unsupported PDF/X declaration: {v:?}")),
            Ok(None) => {
                Err("no PDF/X standard declared; pass `standard`: \"x4\" or \"x1a\"".into())
            }
            Err(e) => Err(e.to_string()),
        },
    };
    let (name, raw_issues) = match standard {
        Ok(designcraft_pdf::Standard::PdfX1a) => {
            (Some("PDF/X-1a:2003"), designcraft_pdf::check_pdfx1a(bytes))
        }
        Ok(_) => (Some("PDF/X-4"), designcraft_pdf::check_pdfx4(bytes)),
        Err(msg) => (None, vec![msg]),
    };
    let (warnings, issues): (Vec<String>, Vec<String>) = raw_issues
        .into_iter()
        .partition(|i| i.starts_with("warning: "));
    let warnings: Vec<&str> = warnings
        .iter()
        .map(|w| w.trim_start_matches("warning: "))
        .collect();
    json!({
        "path": display_path,
        "standard": name,
        "valid": issues.is_empty(),
        "issues": issues,
        "warnings": warnings,
    })
}

fn compose_contact_sheet_images(
    imgs: &[DynamicImage],
    out_path: &Path,
    columns: usize,
    tile_w: u32,
) -> Result<(u32, u32, usize)> {
    if imgs.is_empty() {
        bail!("cannot compose empty contact sheet");
    }
    let cols = columns.max(1).min(imgs.len());
    let rows = imgs.len().div_ceil(cols);
    let tile_w = tile_w.clamp(240, 1600);
    let (w0, h0) = imgs[0].dimensions();
    let tile_h = ((f64::from(tile_w) * f64::from(h0)) / f64::from(w0.max(1)))
        .round()
        .max(120.0) as u32;

    let pad: u32 = 36;
    let shadow: u32 = 6;
    let gw = (cols as u32) * tile_w + ((cols as u32) + 1) * pad;
    let gh = (rows as u32) * tile_h + ((rows as u32) + 1) * pad;

    let mut canvas = RgbImage::from_pixel(gw, gh, Rgb([236, 234, 228]));
    let shadow_col = Rgb([196, 193, 186]);
    let border_col = Rgb([72, 72, 72]);

    for (idx, im) in imgs.iter().enumerate() {
        let r = (idx / cols) as u32;
        let c = (idx % cols) as u32;
        let x0 = pad + c * (tile_w + pad);
        let y0 = pad + r * (tile_h + pad);

        // Subtle print drop shadow.
        for sy in (y0 + shadow)..(y0 + tile_h + shadow).min(gh) {
            for sx in (x0 + shadow)..(x0 + tile_w + shadow).min(gw) {
                canvas.put_pixel(sx, sy, shadow_col);
            }
        }

        let thumb = im
            .resize_exact(tile_w, tile_h, FilterType::Lanczos3)
            .to_rgb8();
        canvas.copy_from(&thumb, x0, y0)?;

        // Crisp 2px outer border.
        for t in 0..2u32 {
            for sx in x0..(x0 + tile_w) {
                canvas.put_pixel(sx, y0 + t, border_col);
                canvas.put_pixel(sx, y0 + tile_h - 1 - t, border_col);
            }
            for sy in y0..(y0 + tile_h) {
                canvas.put_pixel(x0 + t, sy, border_col);
                canvas.put_pixel(x0 + tile_w - 1 - t, sy, border_col);
            }
        }
    }

    let bytes = encode_compact_jpeg(&DynamicImage::ImageRgb8(canvas), 90)?;
    std::fs::write(out_path, &bytes)?;
    Ok((gw, gh, bytes.len()))
}

fn resize_to_max_dim(img: &DynamicImage, max_dim: u32) -> DynamicImage {
    let max_dim = max_dim.max(128);
    let (w, h) = img.dimensions();
    if w.max(h) <= max_dim {
        img.clone()
    } else {
        img.resize(max_dim, max_dim, FilterType::Lanczos3)
    }
}

fn encode_compact_jpeg(img: &DynamicImage, initial_quality: u8) -> Result<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut quality = initial_quality;
    loop {
        let mut buf = Cursor::new(Vec::new());
        let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
        enc.encode_image(&rgb)?;
        let out = buf.into_inner();
        if out.len() <= MAX_INLINE_PREVIEW_BYTES || quality <= 55 {
            return Ok(out);
        }
        quality = quality.saturating_sub(12);
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn action_help() -> Value {
    json!({
        "tool_success": true,
        "actions": {
            "doctor": "Inspect DesignCraft version, command count, CRAFT_FONTS_DIR, and exact installed CJK/Latin font availability.",
            "commands": "List DesignCraft .dcs commands (optional `filter`).",
            "describe": "Show exact JSON parameter schema for one `command` id.",
            "build": "Run a .dcs script (`script_path`, `script`, or `steps`), save `.designcraft`, export PDF/X-4 & IDML, run overset/preflight/font/bounds/PDF-X audits, render PNG pages (`render_dir`), and optionally build a pure-Rust contact-sheet `gallery` returned as an inline MCP image.",
            "render": "Render one `page` (1-based) to `output` or all pages to `output_dir` from an existing `.designcraft` file.",
            "validate_pdf": "Validate a PDF against PDF/X-4 or PDF/X-1a.",
            "review_sheet": "Compose rendered page PNGs (or a `.designcraft` document) into a pure-Rust contact-sheet JPEG and return it inline.",
            "inspect": "Load an image (`path`) or render a `page` from `.designcraft` (`input`), optionally crop to normalized `[x0, y0, x1, y1]`, and return a crisp inline JPEG."
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ws(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "octos-designcraft-{tag}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn doctor_commands_and_describe_work() {
        let ws = temp_ws("doctor");
        let mut ctx = Context::new(&ws).unwrap();

        let doc = ctx
            .execute_top_level(json!({ "action": "doctor" }))
            .unwrap();
        assert_eq!(doc["tool_success"], true);
        assert_eq!(doc["engine"], "designcraft");
        assert!(doc["command_count"].as_u64().unwrap() > 100);

        let cmds = ctx
            .execute_top_level(json!({ "action": "commands", "filter": "table." }))
            .unwrap();
        assert!(cmds["count"].as_u64().unwrap() >= 3);

        let desc = ctx
            .execute_top_level(json!({ "action": "describe", "command": "table.setCell" }))
            .unwrap();
        assert_eq!(desc["command"]["id"], "table.setCell");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn build_exports_audits_renders_gallery_and_inspect_crop() {
        let ws = temp_ws("build");
        let mut ctx = Context::new(&ws).unwrap();

        let script = r#"
file.new {"width": 612.0, "height": 792.0, "pages": 2, "facingPages": false, "intent": "print", "units": "points", "margins": {"top": 36, "bottom": 36, "inside": 36, "outside": 36}, "columns": 2, "gutter": 12.0, "title": "Unit Test Edition"}
swatch.create {"name": "Ink", "color": {"c": 0, "m": 0, "y": 0, "k": 94}}
frame.create {"spread": 0, "rect": [36.0, 36.0, 576.0, 140.0], "content": "text", "text": "Octos DesignCraft Print Edition"}
frame.create {"spread": 1, "rect": [36.0, 36.0, 576.0, 140.0], "content": "text", "text": "Page Two Analysis"}
"#;
        let res = ctx
            .execute_top_level(json!({
                "action": "build",
                "script": script,
                "save": "out/test.designcraft",
                "export_pdf": "out/test.pdf",
                "export_idml": "out/test.idml",
                "render_dir": "out/pages",
                "scale": 1.0,
                "gallery": "out/gallery.jpg",
                "gallery_columns": 2,
                "gallery_tile_width": 400
            }))
            .unwrap();

        assert_eq!(res["tool_success"], true, "build result: {res}");
        assert_eq!(res["completed"], 4);
        assert_eq!(res["audit"]["pages"], 2);
        assert_eq!(res["audit"]["stories"]["overset_count"], 0);
        assert_eq!(res["audit"]["preflight"]["errors"], 0);
        assert_eq!(res["audit"]["preflight"]["warnings"], 0);
        assert_eq!(res["audit"]["bounds"]["out_of_bounds_count"], 0);
        assert_eq!(res["pdf_validation"]["valid"], true);
        assert!(ws.join("out/test.designcraft").exists());
        assert!(ws.join("out/test.pdf").exists());
        assert!(ws.join("out/test.idml").exists());
        assert!(ws.join("out/pages/page-001.png").exists());
        assert!(ws.join("out/pages/page-002.png").exists());
        assert!(ws.join("out/gallery.jpg").exists());
        assert_eq!(res["model_media"].as_array().unwrap().len(), 1);

        // Inspect cropped top-left of page 1
        let insp = ctx
            .execute_top_level(json!({
                "action": "inspect",
                "path": "out/pages/page-001.png",
                "crop": [0.0, 0.0, 0.5, 0.25],
                "max_dim": 600
            }))
            .unwrap();
        assert_eq!(insp["tool_success"], true);
        assert_eq!(insp["model_media"].as_array().unwrap().len(), 1);

        // Negative confinement check: escaping workspace must fail
        let escaped = ctx.execute_top_level(json!({
            "action": "inspect",
            "path": "../../etc/passwd"
        }));
        assert!(escaped.is_err());

        let _ = std::fs::remove_dir_all(&ws);
    }
}
