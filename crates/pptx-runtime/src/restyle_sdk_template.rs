// Zero-dependency pure-Rust DeckCraft restyle SDK (Edition 2024).
// Works with both `mod restyle_sdk; use restyle_sdk::*;` and `include!("restyle_sdk.rs");`.
// Compile & run in ~0.3s: rustc --edition 2024 build_slide.rs -o build_slide && ./build_slide

use std::fmt::Display;
use std::io::Write;
use std::process::{Command, Stdio};

// Warm Morandi KDN technical-report palette
#[allow(dead_code)]
pub const INK: &str = "#352F2D";
#[allow(dead_code)]
pub const SLATE: &str = "#425D64";
#[allow(dead_code)]
pub const CLAY: &str = "#86534A";
#[allow(dead_code)]
pub const MUTED: &str = "#615952";
#[allow(dead_code)]
pub const RULE: &str = "#ACA198";
#[allow(dead_code)]
pub const ROSE: &str = "#C9A79E";
#[allow(dead_code)]
pub const MIST: &str = "#AAB5B7";
#[allow(dead_code)]
pub const PINK: &str = "#EFDFDA";
#[allow(dead_code)]
pub const ICE: &str = "#DBE3E5";
#[allow(dead_code)]
pub const PAPER: &str = "#F5F2EE";
#[allow(dead_code)]
pub const WHITE: &str = "#FFFFFF";

#[derive(Clone, Debug)]
pub struct Txt {
    shape_index: usize,
    bounds: [f64; 4],
    size_pt: Option<f64>,
    para_sizes_pt: Vec<f64>,
    color: Option<String>,
    para_colors: Vec<String>,
    emphasis_color: Option<String>,
    bold: Option<bool>,
    para_bolds: Vec<bool>,
    italic: Option<bool>,
    font: String,
    latin_font: String,
    align: String,
    anchor: String,
    wrap: bool,
    rotation: Option<f64>,
    line_spacing: Option<f64>,
}

pub fn txt(shape_index: usize, x: f64, y: f64, w: f64, h: f64) -> Txt {
    Txt {
        shape_index,
        bounds: [x, y, w, h],
        size_pt: None,
        para_sizes_pt: Vec::new(),
        color: Some(INK.to_string()),
        para_colors: Vec::new(),
        emphasis_color: None,
        bold: None,
        para_bolds: Vec::new(),
        italic: None,
        font: "Noto Sans SC".to_string(),
        latin_font: "Inter".to_string(),
        align: "left".to_string(),
        anchor: "middle".to_string(),
        wrap: true,
        rotation: None,
        line_spacing: None,
    }
}

impl Txt {
    pub fn size(mut self, pt: f64) -> Self {
        self.size_pt = Some(pt);
        self
    }
    pub fn para_sizes(mut self, sizes: &[f64]) -> Self {
        self.para_sizes_pt = sizes.to_vec();
        self
    }
    pub fn color(mut self, hex: impl AsRef<str>) -> Self {
        self.color = Some(hex.as_ref().to_string());
        self
    }
    pub fn para_colors(mut self, cols: &[&str]) -> Self {
        self.para_colors = cols.iter().map(|s| (*s).to_string()).collect();
        self
    }
    pub fn emphasis(mut self, hex: impl AsRef<str>) -> Self {
        self.emphasis_color = Some(hex.as_ref().to_string());
        self
    }
    pub fn bold(mut self, v: bool) -> Self {
        self.bold = Some(v);
        self
    }
    pub fn para_bolds(mut self, flags: &[bool]) -> Self {
        self.para_bolds = flags.to_vec();
        self
    }
    pub fn italic(mut self, v: bool) -> Self {
        self.italic = Some(v);
        self
    }
    pub fn font(mut self, name: impl AsRef<str>) -> Self {
        self.font = name.as_ref().to_string();
        self
    }
    pub fn latin(mut self, name: impl AsRef<str>) -> Self {
        self.latin_font = name.as_ref().to_string();
        self
    }
    pub fn align(mut self, a: impl AsRef<str>) -> Self {
        self.align = a.as_ref().to_string();
        self
    }
    pub fn anchor(mut self, a: impl AsRef<str>) -> Self {
        self.anchor = a.as_ref().to_string();
        self
    }
    pub fn wrap(mut self, v: bool) -> Self {
        self.wrap = v;
        self
    }
    pub fn rot(mut self, deg: f64) -> Self {
        self.rotation = Some(deg);
        self
    }
    pub fn line_spacing(mut self, v: f64) -> Self {
        self.line_spacing = Some(v);
        self
    }

    fn to_json(&self) -> String {
        let mut fields = vec![
            format!("\"shape_index\":{}", self.shape_index),
            format!(
                "\"box\":[{:.2},{:.2},{:.2},{:.2}]",
                self.bounds[0], self.bounds[1], self.bounds[2], self.bounds[3]
            ),
            format!("\"align\":{}", jstr(&self.align)),
            format!("\"anchor\":{}", jstr(&self.anchor)),
            format!("\"wrap\":{}", self.wrap),
            format!("\"font\":{}", jstr(&self.font)),
            format!("\"latin_font\":{}", jstr(&self.latin_font)),
        ];
        if let Some(sz) = self.size_pt {
            fields.push(format!("\"size_pt\":{:.2}", sz));
        }
        if !self.para_sizes_pt.is_empty() {
            let items: Vec<String> = self.para_sizes_pt.iter().map(|v| format!("{:.2}", v)).collect();
            fields.push(format!("\"para_sizes_pt\":[{}]", items.join(",")));
        }
        if let Some(c) = &self.color {
            fields.push(format!("\"color\":{}", jstr(c)));
        }
        if !self.para_colors.is_empty() {
            let items: Vec<String> = self.para_colors.iter().map(|c| jstr(c)).collect();
            fields.push(format!("\"para_colors\":[{}]", items.join(",")));
        }
        if let Some(e) = &self.emphasis_color {
            fields.push(format!("\"emphasis_color\":{}", jstr(e)));
        }
        if let Some(b) = self.bold {
            fields.push(format!("\"bold\":{}", b));
        }
        if !self.para_bolds.is_empty() {
            let items: Vec<String> = self.para_bolds.iter().map(|b| b.to_string()).collect();
            fields.push(format!("\"para_bolds\":[{}]", items.join(",")));
        }
        if let Some(i) = self.italic {
            fields.push(format!("\"italic\":{}", i));
        }
        if let Some(r) = self.rotation {
            fields.push(format!("\"rotation\":{:.2}", r));
        }
        if let Some(ls) = self.line_spacing {
            fields.push(format!("\"line_spacing\":{:.3}", ls));
        }
        format!("{{{}}}", fields.join(","))
    }
}

#[derive(Clone, Debug)]
pub struct Shp {
    id: String,
    preset: String,
    bounds: [f64; 4],
    color: String,
    border_color: Option<String>,
    border_pt: Option<f64>,
    dash: Option<String>,
    head_end: Option<String>,
    tail_end: Option<String>,
    path: Option<String>,
    corner_radius_pt: Option<f64>,
    z: i32,
    rotation: f64,
}

#[allow(dead_code)]
pub fn rect(id: impl Display, x: f64, y: f64, w: f64, h: f64) -> Shp {
    Shp {
        id: id.to_string(),
        preset: "rect".to_string(),
        bounds: [x, y, w, h],
        color: "none".to_string(),
        border_color: None,
        border_pt: None,
        dash: None,
        head_end: None,
        tail_end: None,
        path: None,
        corner_radius_pt: None,
        z: 0,
        rotation: 0.0,
    }
}

#[allow(dead_code)]
pub fn dot(id: impl Display, cx: f64, cy: f64, r: f64, fill: impl AsRef<str>) -> Shp {
    Shp {
        id: id.to_string(),
        preset: "ellipse".to_string(),
        bounds: [cx - r, cy - r, 2.0 * r, 2.0 * r],
        color: fill.as_ref().to_string(),
        border_color: None,
        border_pt: None,
        dash: None,
        head_end: None,
        tail_end: None,
        path: None,
        corner_radius_pt: None,
        z: 0,
        rotation: 0.0,
    }
}

/// True circular hollow ring centered at `(cx, cy)` with radius `r` (avoids squarish rounded-rect artifacts).
#[allow(dead_code)]
pub fn ring(
    id: impl Display,
    cx: f64,
    cy: f64,
    r: f64,
    border: impl AsRef<str>,
    pt: f64,
) -> Shp {
    Shp {
        id: id.to_string(),
        preset: "ellipse".to_string(),
        bounds: [cx - r, cy - r, 2.0 * r, 2.0 * r],
        color: "none".to_string(),
        border_color: Some(border.as_ref().to_string()),
        border_pt: Some(pt),
        dash: None,
        head_end: None,
        tail_end: None,
        path: None,
        corner_radius_pt: None,
        z: 0,
        rotation: 0.0,
    }
}

#[allow(dead_code)]
pub fn seg(
    id: impl Display,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    color: impl AsRef<str>,
    pt: f64,
) -> Shp {
    let min_x = x0.min(x1);
    let min_y = y0.min(y1);
    let w = (x0.max(x1) - min_x).max(1.0);
    let h = (y0.max(y1) - min_y).max(1.0);
    let path = format!(
        "M {:.2} {:.2} L {:.2} {:.2}",
        x0 - min_x,
        y0 - min_y,
        x1 - min_x,
        y1 - min_y
    );
    Shp {
        id: id.to_string(),
        preset: "path".to_string(),
        bounds: [min_x, min_y, w, h],
        color: "none".to_string(),
        border_color: Some(color.as_ref().to_string()),
        border_pt: Some(pt),
        dash: None,
        head_end: None,
        tail_end: None,
        path: Some(path),
        corner_radius_pt: None,
        z: 0,
        rotation: 0.0,
    }
}

#[allow(dead_code)]
pub fn hline(id: impl Display, x0: f64, x1: f64, y: f64, color: impl AsRef<str>, pt: f64) -> Shp {
    seg(id, x0, y, x1, y, color, pt).z(-5)
}

#[allow(dead_code)]
pub fn vline(id: impl Display, x: f64, y0: f64, y1: f64, color: impl AsRef<str>, pt: f64) -> Shp {
    seg(id, x, y0, x, y1, color, pt).z(-5)
}

#[allow(dead_code)]
pub fn arrow(
    id: impl Display,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    color: impl AsRef<str>,
    pt: f64,
) -> Shp {
    seg(id, x0, y0, x1, y1, color, pt).tail_end("triangle")
}

/// Smooth elliptical arc in screen pt coords (0 deg = right, 90 deg = down, increasing = clockwise).
#[allow(dead_code)]
pub fn arc(
    id: impl Display,
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
    deg0: f64,
    deg1: f64,
    color: impl AsRef<str>,
    pt: f64,
) -> Shp {
    let steps = 28usize;
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let a = (deg0 + (deg1 - deg0) * (i as f64 / steps as f64)).to_radians();
        pts.push((cx + rx * a.cos(), cy + ry * a.sin()));
    }
    let min_x = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let min_y = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max_x = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    let max_y = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    let w = (max_x - min_x).max(2.0);
    let h = (max_y - min_y).max(2.0);
    let mut cmds = Vec::with_capacity(pts.len());
    for (idx, (px, py)) in pts.iter().enumerate() {
        let cmd = if idx == 0 { "M" } else { "L" };
        cmds.push(format!("{cmd} {:.2} {:.2}", px - min_x, py - min_y));
    }
    Shp {
        id: id.to_string(),
        preset: "path".to_string(),
        bounds: [min_x, min_y, w, h],
        color: "none".to_string(),
        border_color: Some(color.as_ref().to_string()),
        border_pt: Some(pt),
        dash: None,
        head_end: None,
        tail_end: Some("triangle".to_string()),
        path: Some(cmds.join(" ")),
        corner_radius_pt: None,
        z: 0,
        rotation: 0.0,
    }
}

impl Shp {
    pub fn preset(mut self, p: impl AsRef<str>) -> Self {
        self.preset = p.as_ref().to_string();
        self
    }
    pub fn fill(mut self, hex: impl AsRef<str>) -> Self {
        self.color = hex.as_ref().to_string();
        self
    }
    pub fn border(mut self, hex: impl AsRef<str>, pt: f64) -> Self {
        self.border_color = Some(hex.as_ref().to_string());
        self.border_pt = Some(pt);
        self
    }
    pub fn radius(mut self, pt: f64) -> Self {
        self.preset = "roundRect".to_string();
        self.corner_radius_pt = Some(pt);
        self
    }
    pub fn dash(mut self, d: impl AsRef<str>) -> Self {
        self.dash = Some(d.as_ref().to_string());
        self
    }
    pub fn head_end(mut self, e: impl AsRef<str>) -> Self {
        self.head_end = Some(e.as_ref().to_string());
        self
    }
    pub fn tail_end(mut self, e: impl AsRef<str>) -> Self {
        self.tail_end = Some(e.as_ref().to_string());
        self
    }
    pub fn no_arrow(mut self) -> Self {
        self.head_end = None;
        self.tail_end = None;
        self
    }
    pub fn path(mut self, d: impl AsRef<str>) -> Self {
        self.preset = "path".to_string();
        self.path = Some(d.as_ref().to_string());
        self
    }
    pub fn z(mut self, v: i32) -> Self {
        self.z = v;
        self
    }
    pub fn rot(mut self, deg: f64) -> Self {
        self.rotation = deg;
        self
    }

    fn to_json(&self) -> String {
        let mut fields = vec![
            format!("\"id\":{}", jstr(&self.id)),
            format!("\"preset\":{}", jstr(&self.preset)),
            format!(
                "\"box\":[{:.2},{:.2},{:.2},{:.2}]",
                self.bounds[0], self.bounds[1], self.bounds[2], self.bounds[3]
            ),
            format!("\"color\":{}", jstr(&self.color)),
            format!("\"z\":{}", self.z),
        ];
        if self.rotation.abs() > 1e-6 {
            fields.push(format!("\"rotation\":{:.2}", self.rotation));
        }
        if let Some(bc) = &self.border_color {
            fields.push(format!("\"border_color\":{}", jstr(bc)));
            fields.push(format!("\"border_pt\":{:.2}", self.border_pt.unwrap_or(0.8)));
        }
        if let Some(d) = &self.dash {
            fields.push(format!("\"dash\":{}", jstr(d)));
        }
        if let Some(h) = &self.head_end {
            fields.push(format!("\"head_end\":{}", jstr(h)));
        }
        if let Some(t) = &self.tail_end {
            fields.push(format!("\"tail_end\":{}", jstr(t)));
        }
        if let Some(p) = &self.path {
            fields.push(format!("\"path\":{}", jstr(p)));
        }
        if let Some(r) = self.corner_radius_pt {
            fields.push(format!("\"corner_radius_pt\":{:.2}", r));
        }
        format!("{{{}}}", fields.join(","))
    }
}

fn jstr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn office_bin() -> String {
    std::env::var("OCTOS_OFFICE_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "octos-office".to_string())
}

fn format_slide_spec_json(
    slide_index: usize,
    background: &str,
    shapes: &[Shp],
    texts: &[Txt],
) -> String {
    let shapes_json: Vec<String> = shapes.iter().map(Shp::to_json).collect();
    let texts_json: Vec<String> = texts.iter().map(Txt::to_json).collect();
    let bg = background.trim();
    let bg_field = if bg.is_empty() {
        String::new()
    } else if bg.starts_with('#')
        || (bg.len() == 6 && bg.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        format!("  \"canvas_color\": {},\n", jstr(bg.trim_start_matches('#')))
    } else {
        format!("  \"background\": {},\n", jstr(bg))
    };
    format!(
        "{{\n  \"slide_index\": {slide_index},\n{bg_field}  \"shapes\": [\n    {}\n  ],\n  \"texts\": [\n    {}\n  ]\n}}\n",
        shapes_json.join(",\n    "),
        texts_json.join(",\n    "),
    )
}

/// Write `slide_spec.json` + `restyle.json` without spawning `octos-office`.
#[allow(dead_code)]
pub fn emit_slide_spec(slide_index: usize, background: &str, shapes: &[Shp], texts: &[Txt]) {
    let slide_json = format_slide_spec_json(slide_index, background, shapes, texts);
    let restyle_json = format!(
        "{{\n  \"units\": \"pt\",\n  \"strict_text_preservation\": true,\n  \"slides\": [\n{slide_json}  ]\n}}\n"
    );
    std::fs::write("slide_spec.json", &slide_json).expect("write slide_spec.json");
    std::fs::write("restyle.json", &restyle_json).expect("write restyle.json");
}

/// Write `slide_spec.json` + `restyle.json`, run pure-Rust `octos-office pptx-tool`,
/// render `output/view.jpg` + print the pure-Rust geometry & blank-plate ink audit JSON.
/// When `OCTOS_RESTYLE_SPEC_ONLY=1` is set (used by `workflow_driver`), writes specs and returns immediately.
#[allow(dead_code)]
pub fn build_and_audit(slide_index: usize, background: &str, shapes: &[Shp], texts: &[Txt]) {
    build_and_audit_source(
        "inputs/source-r11.pptx",
        slide_index,
        background,
        shapes,
        texts,
    );
}

#[allow(dead_code)]
pub fn build_and_audit_source(
    source_pptx: &str,
    slide_index: usize,
    background: &str,
    shapes: &[Shp],
    texts: &[Txt],
) {
    emit_slide_spec(slide_index, background, shapes, texts);
    if std::env::var("OCTOS_RESTYLE_SPEC_ONLY").as_deref() == Ok("1") {
        return;
    }
    std::fs::create_dir_all("output").expect("create output dir");

    let extra_ref = if std::path::Path::new("inputs/design-ref.jpg").exists() {
        ",\"reference\":\"inputs/design-ref.jpg\",\"compare_jpg\":\"output/compare.jpg\""
    } else {
        ""
    };
    let req = format!(
        "{{\"action\":\"restyle\",\"source\":{},\"spec\":\"restyle.json\",\"output\":\"output/slide-{slide_index:02}.pptx\",\"render_dir\":\"output/rendered\",\"render_pages\":[{slide_index}],\"width\":1376,\"view_jpg\":\"output/view.jpg\",\"view_width\":960,\"compact\":true{extra_ref}}}",
        jstr(source_pptx),
    );
    let mut child = Command::new(office_bin())
        .args(["pptx-tool", "--workspace", "."])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn octos-office pptx-tool");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(req.as_bytes())
        .expect("write pptx-tool stdin");
    let out = child.wait_with_output().expect("wait octos-office");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || stdout.contains("\"success\":false") {
        eprintln!("DeckCraft restyle failed:\nSTDOUT: {stdout}\nSTDERR: {stderr}");
        std::process::exit(1);
    }
    println!("{stdout}");
}
