//! Pure-Rust raster-to-vector tracing backed by `vtracer` (visioncortex).
//!
//! Converts flat icons, diagrams, arrows, logos, and line art into native
//! editable OOXML `a:custGeom` Bezier `NativeShape`s for DeckCraft without
//! PowerPoint, LibreOffice, Python, or multi-GB external dependencies.

use crate::{Context, spec::NativeShape, string};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use vtracer::{
    Clustering, ColorImage, Config, FitMode, Hierarchical, Preset,
    ir::{MultiPath, PathCmd},
};

const DEFAULT_MAX_SHAPES: usize = 64;
const DEFAULT_MIN_AREA_PX: f64 = 16.0;

/// Configuration for raster-to-vector tracing (`"vectorize": true` or detailed object).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VectorizeSpec {
    Flag(bool),
    Options(VectorizeOptions),
}

impl VectorizeSpec {
    pub fn is_enabled(&self) -> bool {
        match self {
            Self::Flag(b) => *b,
            Self::Options(o) => o.enabled,
        }
    }

    pub fn options(&self) -> VectorizeOptions {
        match self {
            Self::Flag(_) => VectorizeOptions::default(),
            Self::Options(o) => o.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VectorizeOptions {
    pub enabled: bool,
    /// `"auto"` / `"color"` / `"logo"` (default: Poster color spline), `"bw"`, or `"photo"`.
    pub mode: String,
    /// Target palette size for color quantization (default 10).
    pub colors: u32,
    /// Minimum speckle side length in pixels (`filter_speckle`, default 4 -> 16 px²).
    pub noise: u32,
    /// Drop white/background areas touching the crop edge (default true).
    pub ignore_white: bool,
    /// Optional explicit background hex color `#RRGGBB` to drop.
    pub ignore_color: Option<String>,
    /// Maximum number of native `a:custGeom` shapes emitted (default 64).
    pub max_shapes: usize,
    /// Minimum bounding-box area (px²) per traced shape (default 16).
    pub min_pixels: usize,
    /// Curve simplification tolerance in px (default 1.0).
    pub simplify: f64,
}

impl Default for VectorizeOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "auto".into(),
            colors: 10,
            noise: 4,
            ignore_white: true,
            ignore_color: None,
            max_shapes: DEFAULT_MAX_SHAPES,
            min_pixels: DEFAULT_MIN_AREA_PX as usize,
            simplify: 1.0,
        }
    }
}

pub struct TraceShapesOutput {
    pub shapes: Vec<NativeShape>,
    pub palette: Vec<String>,
    pub total_paths: usize,
    pub truncated_paths: usize,
    pub command_count: usize,
}

/// Trace an RGBA8 raster into native DeckCraft `NativeShape`s mapped to `target_box`
/// (`[x, y, w, h]` in canvas pixels).
pub fn trace_rgba_to_shapes(
    rgba: &[u8],
    img_w: u32,
    img_h: u32,
    target_box: [f64; 4],
    id_prefix: &str,
    opts: &VectorizeOptions,
    z: Option<i32>,
) -> Result<TraceShapesOutput> {
    ensure!(img_w > 0 && img_h > 0, "cannot trace empty image");
    ensure!(
        rgba.len() == (img_w as usize) * (img_h as usize) * 4,
        "invalid RGBA buffer length for {img_w}x{img_h}"
    );
    ensure!(
        target_box.iter().all(|v| v.is_finite()) && target_box[2] > 0.0 && target_box[3] > 0.0,
        "invalid target_box for vector trace"
    );

    let mut pixels = rgba.to_vec();
    let ignore_rgb = opts
        .ignore_color
        .as_deref()
        .and_then(parse_hex_rgb)
        .or_else(|| {
            if opts.ignore_white {
                sample_edge_bg_rgb(&pixels, img_w as usize, img_h as usize)
                    .or(Some([255, 255, 255]))
            } else {
                None
            }
        });
    if let Some(bg) = ignore_rgb {
        strip_edge_background_rgba(&mut pixels, img_w as usize, img_h as usize, bg);
    }

    let color_img = ColorImage {
        pixels,
        width: img_w as usize,
        height: img_h as usize,
    };
    let cfg = build_vtracer_config(opts);
    let pipeline = cfg
        .build()
        .map_err(|e| anyhow::anyhow!("vtracer config error: {e}"))?;
    let doc = pipeline
        .run(&color_img)
        .map_err(|e| anyhow::anyhow!("vtracer trace failed: {e}"))?;

    let scale_x = target_box[2] / f64::from(img_w);
    let scale_y = target_box[3] / f64::from(img_h);
    let min_area = (opts.min_pixels.max(1)) as f64;
    let total_paths = doc.shapes.len();

    // Score each candidate shape by bbox area and filter ignored background / tiny specks.
    let mut candidates: Vec<(usize, f64, [f64; 4])> = Vec::with_capacity(doc.shapes.len());
    for (idx, sh) in doc.shapes.iter().enumerate() {
        let c = sh.paint.color();
        if c.a < 16 {
            continue;
        }
        if let Some(bg) = ignore_rgb
            && rgb_manhattan([c.r, c.g, c.b], bg) <= 28
        {
            continue;
        }
        let Some(bbox) = multipath_bbox(&sh.path) else {
            continue;
        };
        let bw = bbox[2] - bbox[0];
        let bh = bbox[3] - bbox[1];
        if !bw.is_finite() || !bh.is_finite() || bw < 0.5 || bh < 0.5 || bw * bh < min_area {
            continue;
        }
        candidates.push((idx, bw * bh, bbox));
    }

    let max_shapes = opts.max_shapes.clamp(1, 512);
    let truncated_paths = candidates.len().saturating_sub(max_shapes);
    if candidates.len() > max_shapes {
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        candidates.truncate(max_shapes);
        candidates.sort_by_key(|(i, _, _)| *i);
    }

    let mut shapes = Vec::with_capacity(candidates.len());
    let mut palette_set = BTreeSet::new();
    let mut command_count = 0usize;

    for (out_idx, (src_idx, _, bbox)) in candidates.into_iter().enumerate() {
        let sh = &doc.shapes[src_idx];
        let c = sh.paint.color();
        let hex = format!("{:02X}{:02X}{:02X}", c.r, c.g, c.b);
        let (d, cmds) = multipath_to_local_svg(&sh.path, bbox[0], bbox[1], scale_x, scale_y);
        if d.is_empty() {
            continue;
        }
        command_count += cmds;
        palette_set.insert(hex.clone());
        let cx = target_box[0] + bbox[0] * scale_x;
        let cy = target_box[1] + bbox[1] * scale_y;
        let cw = ((bbox[2] - bbox[0]) * scale_x).max(1.0);
        let ch = ((bbox[3] - bbox[1]) * scale_y).max(1.0);
        shapes.push(NativeShape {
            id: format!("{id_prefix}-{:02}", out_idx + 1),
            preset: "rect".into(),
            bounds: [
                (cx * 10.0).round() / 10.0,
                (cy * 10.0).round() / 10.0,
                (cw * 10.0).round() / 10.0,
                (ch * 10.0).round() / 10.0,
            ],
            color: hex,
            border_color: None,
            border_pt: None,
            dash: None,
            head_end: None,
            tail_end: None,
            path: Some(d),
            corner_radius_pt: None,
            z,
            rotation: 0.0,
        });
    }

    Ok(TraceShapesOutput {
        shapes,
        palette: palette_set.into_iter().collect(),
        total_paths,
        truncated_paths,
        command_count,
    })
}

/// Sample the dominant opaque border RGB color when >= 55% of crop perimeter pixels
/// agree within Manhattan distance 24, so non-white paper backgrounds (e.g. `#F2F0ED`)
/// strip cleanly without requiring an explicit `ignore_color`.
fn sample_edge_bg_rgb(rgba: &[u8], w: usize, h: usize) -> Option<[u8; 3]> {
    if w < 4 || h < 4 {
        return None;
    }
    let mut rs = Vec::with_capacity(2 * (w + h));
    let mut gs = Vec::with_capacity(2 * (w + h));
    let mut bs = Vec::with_capacity(2 * (w + h));
    let mut push = |x: usize, y: usize| {
        let o = (y * w + x) * 4;
        if rgba[o + 3] >= 200 {
            rs.push(rgba[o]);
            gs.push(rgba[o + 1]);
            bs.push(rgba[o + 2]);
        }
    };
    for x in 0..w {
        push(x, 0);
        push(x, h - 1);
    }
    for y in 1..(h - 1) {
        push(0, y);
        push(w - 1, y);
    }
    if rs.len() < 8 {
        return None;
    }
    let mut sr = rs.clone();
    let mut sg = gs.clone();
    let mut sb = bs.clone();
    sr.sort_unstable();
    sg.sort_unstable();
    sb.sort_unstable();
    let med = [sr[sr.len() / 2], sg[sg.len() / 2], sb[sb.len() / 2]];
    let matched = (0..rs.len())
        .filter(|&i| rgb_manhattan([rs[i], gs[i], bs[i]], med) <= 24)
        .count();
    ((matched as f64) / (rs.len() as f64) >= 0.55).then_some(med)
}

fn build_vtracer_config(opts: &VectorizeOptions) -> Config {
    let mut cfg = match opts.mode.trim().to_ascii_lowercase().as_str() {
        "bw" | "blackwhite" | "black_and_white" => Config::from_preset(Preset::Bw),
        "photo" => Config::from_preset(Preset::Photo),
        _ => Config::from_preset(Preset::Poster),
    };
    if cfg.clustering == Clustering::ColorCluster {
        cfg.max_colors = Some((opts.colors as usize).clamp(2, 64));
    }
    cfg.hierarchical = Hierarchical::Stacked;
    cfg.mode = FitMode::Spline;
    cfg.filter_speckle = (opts.noise as usize).clamp(1, 128);
    if opts.simplify.is_finite() && opts.simplify > 0.0 {
        cfg.simplify = Some(opts.simplify.clamp(0.1, 10.0));
    }
    cfg.optimize = 1;
    cfg
}

fn parse_hex_rgb(raw: &str) -> Option<[u8; 3]> {
    let h: String = raw
        .trim()
        .trim_start_matches('#')
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(6)
        .collect();
    if h.len() != 6 {
        return None;
    }
    Some([
        u8::from_str_radix(&h[0..2], 16).ok()?,
        u8::from_str_radix(&h[2..4], 16).ok()?,
        u8::from_str_radix(&h[4..6], 16).ok()?,
    ])
}

fn rgb_manhattan(a: [u8; 3], b: [u8; 3]) -> i32 {
    (i32::from(a[0]) - i32::from(b[0])).abs()
        + (i32::from(a[1]) - i32::from(b[1])).abs()
        + (i32::from(a[2]) - i32::from(b[2])).abs()
}

fn strip_edge_background_rgba(rgba: &mut [u8], w: usize, h: usize, bg: [u8; 3]) {
    let mut visited = vec![false; w * h];
    let mut queue = VecDeque::new();
    let matches_bg = |buf: &[u8], idx: usize| -> bool {
        let o = idx * 4;
        buf[o + 3] < 16 || rgb_manhattan([buf[o], buf[o + 1], buf[o + 2]], bg) <= 28
    };
    let seed = |x: usize, y: usize, visited: &mut [bool], queue: &mut VecDeque<(usize, usize)>| {
        let idx = y * w + x;
        if !visited[idx] && matches_bg(rgba, idx) {
            visited[idx] = true;
            queue.push_back((x, y));
        }
    };
    for x in 0..w {
        seed(x, 0, &mut visited, &mut queue);
        seed(x, h - 1, &mut visited, &mut queue);
    }
    for y in 0..h {
        seed(0, y, &mut visited, &mut queue);
        seed(w - 1, y, &mut visited, &mut queue);
    }
    while let Some((x, y)) = queue.pop_front() {
        let o = (y * w + x) * 4;
        rgba[o + 3] = 0;
        for (nx, ny) in [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ] {
            if nx < w && ny < h {
                let nidx = ny * w + nx;
                if !visited[nidx] && matches_bg(rgba, nidx) {
                    visited[nidx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }
}

fn multipath_bbox(mp: &MultiPath) -> Option<[f64; 4]> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut include = |x: f64, y: f64| {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    };
    for sp in &mp.subpaths {
        for cmd in &sp.commands {
            match *cmd {
                PathCmd::MoveTo(p) | PathCmd::LineTo(p) => include(p.x, p.y),
                PathCmd::CubicTo(c1, c2, p) => {
                    include(c1.x, c1.y);
                    include(c2.x, c2.y);
                    include(p.x, p.y);
                }
                PathCmd::Close => {}
            }
        }
    }
    (min_x.is_finite() && max_x.is_finite()).then_some([min_x, min_y, max_x, max_y])
}

fn multipath_to_local_svg(mp: &MultiPath, ox: f64, oy: f64, sx: f64, sy: f64) -> (String, usize) {
    let mut out = String::new();
    let mut count = 0usize;
    let fmt = |v: f64| -> f64 { (v * 10.0).round() / 10.0 };
    let px = |x: f64| fmt((x - ox) * sx);
    let py = |y: f64| fmt((y - oy) * sy);
    for sp in &mp.subpaths {
        for cmd in &sp.commands {
            if !out.is_empty() {
                out.push(' ');
            }
            count += 1;
            match *cmd {
                PathCmd::MoveTo(p) => {
                    let _ = write!(out, "M {} {}", px(p.x), py(p.y));
                }
                PathCmd::LineTo(p) => {
                    let _ = write!(out, "L {} {}", px(p.x), py(p.y));
                }
                PathCmd::CubicTo(c1, c2, p) => {
                    let _ = write!(
                        out,
                        "C {} {} {} {} {} {}",
                        px(c1.x),
                        py(c1.y),
                        px(c2.x),
                        py(c2.y),
                        px(p.x),
                        py(p.y)
                    );
                }
                PathCmd::Close => out.push('Z'),
            }
        }
    }
    (out, count)
}

/// `pptx_tool` action `"trace_vectors"`: trace a raster image (or cropped region)
/// into native DeckCraft `NativeShape` JSON entries (`a:custGeom` Bezier paths).
pub fn trace_action(ctx: &Context, r: &Value) -> Result<Value> {
    let input_path = ctx.path(string(r, "input")?)?;
    let img = crate::review::load_image(ctx, &input_path)?;
    let (full_w, full_h) = (img.width(), img.height());

    let (crop_rgba, crop_w, crop_h, default_box) = if let Some(b) = r.get("box") {
        let arr = b
            .as_array()
            .filter(|a| a.len() == 4)
            .context("box must be [x, y, width, height]")?;
        let x = arr[0].as_f64().context("box[0] must be number")?;
        let y = arr[1].as_f64().context("box[1] must be number")?;
        let w = arr[2].as_f64().context("box[2] must be number")?;
        let h = arr[3].as_f64().context("box[3] must be number")?;
        ensure!(
            [x, y, w, h].iter().all(|v| v.is_finite()) && w > 0.0 && h > 0.0,
            "invalid crop box"
        );
        let x0 = (x.floor().max(0.0) as u32).min(full_w.saturating_sub(1));
        let y0 = (y.floor().max(0.0) as u32).min(full_h.saturating_sub(1));
        let cw = (w.ceil() as u32).min(full_w - x0).max(1);
        let ch = (h.ceil() as u32).min(full_h - y0).max(1);
        let sub = img.crop_imm(x0, y0, cw, ch).to_rgba8();
        (
            sub.into_raw(),
            cw,
            ch,
            [f64::from(x0), f64::from(y0), f64::from(cw), f64::from(ch)],
        )
    } else {
        (
            img.to_rgba8().into_raw(),
            full_w,
            full_h,
            [0.0, 0.0, f64::from(full_w), f64::from(full_h)],
        )
    };

    let target_box = if let Some(cb) = r.get("canvas_box") {
        let arr = cb
            .as_array()
            .filter(|a| a.len() == 4)
            .context("canvas_box must be [x, y, width, height]")?;
        [
            arr[0].as_f64().context("canvas_box[0]")?,
            arr[1].as_f64().context("canvas_box[1]")?,
            arr[2].as_f64().context("canvas_box[2]")?,
            arr[3].as_f64().context("canvas_box[3]")?,
        ]
    } else {
        default_box
    };

    let mut opts = VectorizeOptions::default();
    if let Some(m) = r.get("mode").and_then(Value::as_str) {
        opts.mode = m.to_string();
    }
    if let Some(c) = r.get("colors").and_then(Value::as_u64) {
        opts.colors = c as u32;
    }
    if let Some(n) = r.get("noise").and_then(Value::as_u64) {
        opts.noise = n as u32;
    }
    if let Some(iw) = r.get("ignore_white").and_then(Value::as_bool) {
        opts.ignore_white = iw;
    }
    if let Some(ic) = r.get("ignore_color").and_then(Value::as_str) {
        opts.ignore_color = Some(ic.to_string());
    }
    if let Some(ms) = r.get("max_shapes").and_then(Value::as_u64) {
        opts.max_shapes = ms as usize;
    }
    if let Some(mp) = r.get("min_pixels").and_then(Value::as_u64) {
        opts.min_pixels = mp as usize;
    }
    if let Some(s) = r.get("simplify").and_then(Value::as_f64) {
        opts.simplify = s;
    }
    let id_prefix = r
        .get("id_prefix")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("vec");
    let z = r.get("z").and_then(Value::as_i64).map(|v| v as i32);

    let out = trace_rgba_to_shapes(&crop_rgba, crop_w, crop_h, target_box, id_prefix, &opts, z)?;
    let result = json!({
        "engine": "vtracer",
        "source": ctx.binding(&input_path)?,
        "source_size_px": [crop_w, crop_h],
        "canvas_box": target_box,
        "palette": out.palette,
        "total_paths": out.total_paths,
        "emitted_shapes": out.shapes.len(),
        "truncated_paths": out.truncated_paths,
        "command_count": out.command_count,
        "shapes": out.shapes
    });
    if let Some(out_rel) = r.get("output").and_then(Value::as_str) {
        ctx.replace_json(ctx.path(out_rel)?, &result)?;
    }
    Ok(result)
}
