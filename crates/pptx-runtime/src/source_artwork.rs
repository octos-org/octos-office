//! Carry explicitly identified reference illustrations across the planner / page-maker boundary.
use crate::{Context, fs, geometry, review, spec};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Cursor, path::Path};

/// Source-image pixel coordinates, including any native text to leave uncovered.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCrop {
    pub bounds: [u32; 4],
    #[serde(default)]
    pub exclude: Vec<[u32; 4]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_quads: Vec<[[f64; 2]; 4]>,
}

impl SourceCrop {
    pub(crate) fn extract(&self, source: &image::DynamicImage) -> Result<Vec<u8>> {
        let [x, y, w, h] = self.bounds;
        let right = x.checked_add(w).context("crop right edge overflow")?;
        let bottom = y.checked_add(h).context("crop bottom edge overflow")?;
        ensure!(
            w > 0 && h > 0 && right <= source.width() && bottom <= source.height(),
            "source artwork crop outside original image"
        );
        ensure!(
            w < source.width() || h < source.height(),
            "expected local artwork, got full page"
        );
        let mut area = source.crop_imm(x, y, w, h).into_rgba8();
        ensure!(self.exclude.len() <= 10000, "too many text exclusions");
        let cw = w as usize;
        let ch = h as usize;
        let mut excluded = vec![false; cw * ch];
        let mut any_excluded = false;
        for &[left, top, width, height] in &self.exclude {
            let end_x = left.checked_add(width).context("invalid exclusion width")?;
            let end_y = top
                .checked_add(height)
                .context("invalid exclusion height")?;
            ensure!(
                end_x <= source.width() && end_y <= source.height(),
                "text exclusion outside reference"
            );
            for row in top.max(y)..end_y.min(bottom) {
                for col in left.max(x)..end_x.min(right) {
                    excluded[((row - y) as usize) * cw + ((col - x) as usize)] = true;
                    any_excluded = true;
                }
            }
        }
        ensure!(
            self.exclude_quads.len() <= 10000,
            "too many quad exclusions"
        );
        for quad in &self.exclude_quads {
            if rasterize_quad_exclusion(quad, x, y, right, bottom, cw, &mut excluded) {
                any_excluded = true;
            }
        }
        if any_excluded {
            inpaint_excluded_regions(&mut area, &excluded);
        }
        strip_uniform_outer_background(&mut area);
        let mut output = Cursor::new(Vec::new());
        area.write_to(&mut output, image::ImageFormat::Png)?;
        Ok(output.into_inner())
    }
}

/// Rasterize a 4-point convex text quad (in full-slide pixel coords) into the
/// crop's exclusion mask so tilted/rotated text on 3D isometric faces is removed
/// tightly without touching adjacent diagonal bevel edges.
fn rasterize_quad_exclusion(
    quad: &[[f64; 2]; 4],
    x: u32,
    y: u32,
    right: u32,
    bottom: u32,
    cw: usize,
    excluded: &mut [bool],
) -> bool {
    if !quad.iter().flatten().all(|v| v.is_finite()) {
        return false;
    }
    let min_x = quad
        .iter()
        .map(|p| p[0])
        .fold(f64::INFINITY, f64::min)
        .floor()
        .max(f64::from(x)) as u32;
    let max_x = quad
        .iter()
        .map(|p| p[0])
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil()
        .min(f64::from(right)) as u32;
    let min_y = quad
        .iter()
        .map(|p| p[1])
        .fold(f64::INFINITY, f64::min)
        .floor()
        .max(f64::from(y)) as u32;
    let max_y = quad
        .iter()
        .map(|p| p[1])
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil()
        .min(f64::from(bottom)) as u32;
    if max_x <= min_x || max_y <= min_y {
        return false;
    }
    // Expand each corner outward from center by 2px to cover anti-aliased glyph fringes.
    let cx = quad.iter().map(|p| p[0]).sum::<f64>() * 0.25;
    let cy = quad.iter().map(|p| p[1]).sum::<f64>() * 0.25;
    let poly: [[f64; 2]; 4] = std::array::from_fn(|i| {
        let dx = quad[i][0] - cx;
        let dy = quad[i][1] - cy;
        let len = dx.hypot(dy).max(1.0);
        [quad[i][0] + dx / len * 2.0, quad[i][1] + dy / len * 2.0]
    });
    let mut hit = false;
    for row in min_y..max_y {
        let py = f64::from(row) + 0.5;
        for col in min_x..max_x {
            let px = f64::from(col) + 0.5;
            // Winding/cross-product test for convex quad (handles CW and CCW).
            let mut pos = false;
            let mut neg = false;
            for i in 0..4 {
                let a = poly[i];
                let b = poly[(i + 1) % 4];
                let cross = (b[0] - a[0]) * (py - a[1]) - (b[1] - a[1]) * (px - a[0]);
                if cross > 0.0 {
                    pos = true;
                } else if cross < 0.0 {
                    neg = true;
                }
            }
            if !(pos && neg) {
                excluded[((row - y) as usize) * cw + ((col - x) as usize)] = true;
                hit = true;
            }
        }
    }
    hit
}

/// Smoothly fill text-excluded rectangles using inverse-distance weighted
/// boundary colors from outside the masked regions (4-direction sweep).
/// Removes 100% of text pixels without punching ugly white holes through
/// colored artwork (e.g. 3D grey blocks or radial-gradient orbs).
pub(crate) fn inpaint_excluded_regions(area: &mut image::RgbaImage, excluded: &[bool]) {
    let w = area.width() as usize;
    let h = area.height() as usize;
    if w == 0 || h == 0 {
        return;
    }
    let raw: Vec<[u8; 3]> = area.pixels().map(|p| [p.0[0], p.0[1], p.0[2]]).collect();
    let mut left_info: Vec<Option<(usize, [u8; 3])>> = vec![None; w * h];
    let mut right_info: Vec<Option<(usize, [u8; 3])>> = vec![None; w * h];
    let mut up_info: Vec<Option<(usize, [u8; 3])>> = vec![None; w * h];
    let mut down_info: Vec<Option<(usize, [u8; 3])>> = vec![None; w * h];

    let sample_strip = |coords: &[(usize, usize)]| -> [u8; 3] {
        let mut rs = Vec::with_capacity(coords.len());
        let mut gs = Vec::with_capacity(coords.len());
        let mut bs = Vec::with_capacity(coords.len());
        for &(cx, cy) in coords {
            let p = raw[cy * w + cx];
            rs.push(p[0]);
            gs.push(p[1]);
            bs.push(p[2]);
        }
        rs.sort_unstable();
        gs.sort_unstable();
        bs.sort_unstable();
        let m = rs.len() / 2;
        [rs[m], gs[m], bs[m]]
    };

    for r in 0..h {
        let mut last: Option<(usize, [u8; 3])> = None;
        for c in 0..w {
            let idx = r * w + c;
            if !excluded[idx] {
                let mut strip = [(c, r); 3];
                let mut n = 0;
                for off in 0..3 {
                    if let Some(sc) = c.checked_sub(off)
                        && !excluded[r * w + sc]
                    {
                        strip[n] = (sc, r);
                        n += 1;
                    }
                }
                last = Some((c, sample_strip(&strip[..n])));
            } else if let Some((lc, col)) = last {
                left_info[idx] = Some((c - lc, col));
            }
        }
        let mut next: Option<(usize, [u8; 3])> = None;
        for c in (0..w).rev() {
            let idx = r * w + c;
            if !excluded[idx] {
                let mut strip = [(c, r); 3];
                let mut n = 0;
                for off in 0..3 {
                    let sc = c + off;
                    if sc < w && !excluded[r * w + sc] {
                        strip[n] = (sc, r);
                        n += 1;
                    }
                }
                next = Some((c, sample_strip(&strip[..n])));
            } else if let Some((rc, col)) = next {
                right_info[idx] = Some((rc - c, col));
            }
        }
    }

    for c in 0..w {
        let mut last: Option<(usize, [u8; 3])> = None;
        for r in 0..h {
            let idx = r * w + c;
            if !excluded[idx] {
                let mut strip = [(c, r); 3];
                let mut n = 0;
                for off in 0..3 {
                    if let Some(sr) = r.checked_sub(off)
                        && !excluded[sr * w + c]
                    {
                        strip[n] = (c, sr);
                        n += 1;
                    }
                }
                last = Some((r, sample_strip(&strip[..n])));
            } else if let Some((ur, col)) = last {
                up_info[idx] = Some((r - ur, col));
            }
        }
        let mut next: Option<(usize, [u8; 3])> = None;
        for r in (0..h).rev() {
            let idx = r * w + c;
            if !excluded[idx] {
                let mut strip = [(c, r); 3];
                let mut n = 0;
                for off in 0..3 {
                    let sr = r + off;
                    if sr < h && !excluded[sr * w + c] {
                        strip[n] = (c, sr);
                        n += 1;
                    }
                }
                next = Some((r, sample_strip(&strip[..n])));
            } else if let Some((dr, col)) = next {
                down_info[idx] = Some((dr - r, col));
            }
        }
    }

    for r in 0..h {
        for c in 0..w {
            let idx = r * w + c;
            if !excluded[idx] {
                continue;
            }
            let mut wr = 0.0f64;
            let mut wg = 0.0f64;
            let mut wb = 0.0f64;
            let mut wsum = 0.0f64;
            for (dist, col) in [
                left_info[idx],
                right_info[idx],
                up_info[idx],
                down_info[idx],
            ]
            .into_iter()
            .flatten()
            {
                let d = (dist as f64).max(1.0);
                let weight = 1.0 / (d * d);
                wr += f64::from(col[0]) * weight;
                wg += f64::from(col[1]) * weight;
                wb += f64::from(col[2]) * weight;
                wsum += weight;
            }
            if wsum > 0.0 {
                area.get_pixel_mut(c as u32, r as u32).0 = [
                    (wr / wsum).round().clamp(0.0, 255.0) as u8,
                    (wg / wsum).round().clamp(0.0, 255.0) as u8,
                    (wb / wsum).round().clamp(0.0, 255.0) as u8,
                    255,
                ];
            } else {
                area.get_pixel_mut(c as u32, r as u32).0 = [0, 0, 0, 0];
            }
        }
    }
}

/// Turn uniform exterior background pixels connected to the crop perimeter
/// transparent so cropped illustrations and bullet icons blend cleanly onto
/// native vector cards with zero visible rectangular paste seams.
pub(crate) fn strip_uniform_outer_background(area: &mut image::RgbaImage) {
    let w = area.width() as usize;
    let h = area.height() as usize;
    if w < 6 || h < 6 {
        return;
    }
    let color_dist = |a: [u8; 3], b: [u8; 3]| -> u8 {
        a[0].abs_diff(b[0])
            .max(a[1].abs_diff(b[1]))
            .max(a[2].abs_diff(b[2]))
    };

    let mut pr = Vec::with_capacity(2 * (w + h));
    let mut pg = Vec::with_capacity(2 * (w + h));
    let mut pb = Vec::with_capacity(2 * (w + h));
    let mut push_perim = |x: usize, y: usize| {
        let p = area.get_pixel(x as u32, y as u32).0;
        if p[3] >= 200 {
            pr.push(p[0]);
            pg.push(p[1]);
            pb.push(p[2]);
        }
    };
    for x in 0..w {
        push_perim(x, 0);
        push_perim(x, h - 1);
    }
    for y in 1..(h - 1) {
        push_perim(0, y);
        push_perim(w - 1, y);
    }
    if pr.len() < 8 {
        return;
    }
    let mut sr = pr.clone();
    let mut sg = pg.clone();
    let mut sb = pb.clone();
    sr.sort_unstable();
    sg.sort_unstable();
    sb.sort_unstable();
    let bg = [sr[sr.len() / 2], sg[sg.len() / 2], sb[sb.len() / 2]];

    let match_count = (0..pr.len())
        .filter(|&i| color_dist([pr[i], pg[i], pb[i]], bg) <= 14)
        .count();
    if (match_count as f64) / (pr.len() as f64) < 0.60 {
        return;
    }

    let mut visited = vec![false; w * h];
    let mut bg_mask = vec![false; w * h];
    let mut queue = std::collections::VecDeque::new();
    let mut seed = |x: usize, y: usize| {
        let idx = y * w + x;
        if visited[idx] {
            return;
        }
        let p = area.get_pixel(x as u32, y as u32).0;
        if p[3] < 200 || color_dist([p[0], p[1], p[2]], bg) <= 14 {
            visited[idx] = true;
            bg_mask[idx] = true;
            queue.push_back((x, y, [p[0], p[1], p[2]]));
        }
    };
    for x in 0..w {
        seed(x, 0);
        seed(x, h - 1);
    }
    for y in 1..(h - 1) {
        seed(0, y);
        seed(w - 1, y);
    }

    while let Some((cx, cy, prev_rgb)) = queue.pop_front() {
        let nbrs = [
            (cx.wrapping_sub(1), cy),
            (cx + 1, cy),
            (cx, cy.wrapping_sub(1)),
            (cx, cy + 1),
        ];
        for (nx, ny) in nbrs {
            if nx < w && ny < h {
                let idx = ny * w + nx;
                if !visited[idx] {
                    let p = area.get_pixel(nx as u32, ny as u32).0;
                    let rgb = [p[0], p[1], p[2]];
                    if p[3] < 200 || (color_dist(rgb, bg) <= 14 && color_dist(rgb, prev_rgb) <= 9) {
                        visited[idx] = true;
                        bg_mask[idx] = true;
                        queue.push_back((nx, ny, rgb));
                    }
                }
            }
        }
    }

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if bg_mask[idx] {
                area.get_pixel_mut(x as u32, y as u32).0 = [0, 0, 0, 0];
            } else {
                let touches_bg = (x > 0 && bg_mask[idx - 1])
                    || (x + 1 < w && bg_mask[idx + 1])
                    || (y > 0 && bg_mask[idx - w])
                    || (y + 1 < h && bg_mask[idx + w]);
                if touches_bg {
                    let px = area.get_pixel_mut(x as u32, y as u32);
                    let d = color_dist([px.0[0], px.0[1], px.0[2]], bg);
                    if d <= 28 {
                        let alpha = (((f32::from(d) - 10.0) / 18.0).clamp(0.15, 1.0)
                            * f32::from(px.0[3]))
                        .round() as u8;
                        px.0[3] = alpha;
                    }
                }
            }
        }
    }
}

pub(crate) fn pixels(rect: [f64; 4], canvas: [f64; 2], dimensions: (u32, u32)) -> Result<[u32; 4]> {
    let [x, y, w, h] = rect;
    ensure!(
        x >= 0. && y >= 0. && w > 0. && h > 0. && x + w <= canvas[0] && y + h <= canvas[1],
        "artwork measurements outside reference canvas"
    );
    let sx = f64::from(dimensions.0) / canvas[0];
    let sy = f64::from(dimensions.1) / canvas[1];
    let (left, top) = ((x * sx).floor() as u32, (y * sy).floor() as u32);
    Ok([
        left,
        top,
        ((x + w) * sx).ceil().min(dimensions.0.into()) as u32 - left,
        ((y + h) * sy).ceil().min(dimensions.1.into()) as u32 - top,
    ])
}

/// Derive the handoff from existing page-job inputs when both upstream outputs
/// are present. The maker need not repeat their paths or the individual regions.
pub(crate) fn assignment(row: &Value) -> Result<Option<Value>> {
    if let Some(declared) = row.get("source_artwork") {
        return Ok(Some(declared.clone()));
    }
    let Some(inputs) = row["inputs"].as_array() else {
        return Ok(None);
    };
    let by_role = |role: &str| -> Result<Option<&Value>> {
        let mut files = inputs.iter().filter(|file| file["role"] == role);
        let first = files.next();
        ensure!(
            files.next().is_none(),
            "ambiguous source artwork input role {role}"
        );
        Ok(first)
    };
    let (Some(preparation), Some(measurements)) =
        (by_role("preparation")?, by_role("measurements")?)
    else {
        return Ok(None);
    };
    let image = match row.get("reference").filter(|r| r["sha256"].is_string()) {
        Some(reference) => reference,
        None => {
            by_role("design")?.context("prepared source artwork needs the bound reference image")?
        }
    };
    Ok(Some(
        json!({"image":image,"preparation":preparation,"measurements":measurements}),
    ))
}

pub(crate) fn inherit(
    ctx: &Context,
    page: &mut Value,
    handoff: &Value,
    base: &Path,
    expected: &spec::Canvas,
    sources: &mut Vec<Value>,
) -> Result<()> {
    let bound = |key: &str| -> Result<Value> {
        let mut value = handoff[key].clone();
        spec::asset(ctx, &mut value, base).with_context(|| format!("source_artwork.{key}"))?;
        Ok(value)
    };
    let image = bound("image")?;
    let prepared = bound("preparation")?;
    let measured = bound("measurements")?;
    let read_bound = |v: &Value| -> Result<Value> {
        let bytes = ctx.read(ctx.verify(v)?)?;
        ensure!(
            fs::digest(&bytes) == v["sha256"],
            "source artwork input changed"
        );
        Ok(serde_json::from_slice(&bytes)?)
    };
    let measurements = read_bound(&measured)?;
    let plan = read_bound(&prepared)?;
    let canvas: [f64; 2] = serde_json::from_value(measurements["canvas"].clone())?;
    ensure!(
        canvas == [expected.width_px, expected.height_px]
            && measurements["sourceSha256"] == image["sha256"],
        "source artwork measurements belong to a different image or canvas"
    );
    let dimensions = review::image_dimensions(&ctx.verify(&image)?)?;
    ensure!(
        (f64::from(dimensions.0) / f64::from(dimensions.1) - canvas[0] / canvas[1]).abs() < 0.001,
        "source artwork image aspect ratio differs from canvas"
    );
    let native_text: BTreeSet<_> = page["texts"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|t| [t["id"].as_str(), t["copy_id"].as_str()])
        .flatten()
        .map(str::to_owned)
        .collect();
    let layers = page
        .as_object_mut()
        .context("invalid page")?
        .entry("artwork_layers")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("invalid artwork_layers")?;
    let ids: BTreeSet<String> = layers
        .iter()
        .filter_map(|v| v["id"].as_str().map(str::to_owned))
        .collect();
    let graphics = plan["graphics"]
        .as_array()
        .context("missing prepared graphics")?;
    let lines = measurements["lines"]
        .as_array()
        .context("missing source text measurements")?;
    ensure!(
        graphics.len() <= 10000 && lines.len() <= 10000,
        "excessive source artwork input"
    );
    let text: Vec<_> = lines
        .iter()
        .filter(|line| {
            line["id"]
                .as_str()
                .is_some_and(|id| native_text.contains(id))
        })
        .map(|v| geometry::rect(&v["box"]))
        .collect::<Result<_>>()?;
    let mut additions = Vec::new();
    let mut declared_ids = BTreeSet::new();
    for (i, region) in graphics
        .iter()
        .enumerate()
        .filter(|(_, r)| r["treatment"] == "crop")
    {
        let b = geometry::rect(&region["box"])?;
        let measured_region = measurements["graphicRegions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["box"] == region["box"]);
        let id = region["id"]
            .as_str()
            .or_else(|| measured_region.and_then(|r| r["id"].as_str()))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("source-figure-{}", i + 1));
        ensure!(
            declared_ids.insert(id.clone()),
            "duplicate prepared illustration ID {id}"
        );
        if ids.contains(&id) {
            continue;
        }
        let bounds = pixels(b, canvas, dimensions)?;
        ensure!(
            bounds[2] < dimensions.0 || bounds[3] < dimensions.1,
            "cannot inherit a full-page picture"
        );
        let exclude = text
            .iter()
            .filter(|t| {
                t[0] < b[0] + b[2] && b[0] < t[0] + t[2] && t[1] < b[1] + b[3] && b[1] < t[1] + t[3]
            })
            .map(|t| pixels(*t, canvas, dimensions))
            .collect::<Result<_>>()?;
        additions.push(json!({"id":id,"image":image,"box":b,"basis":"Declared reference illustration from page preparation",
            "source_crop":SourceCrop{bounds,exclude,exclude_quads:Vec::new()}}));
    }
    layers.splice(0..0, additions);
    sources.extend([prepared, measured]);
    Ok(())
}
