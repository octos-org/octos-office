//! OCR supplies measured candidates, never authoritative copy or design approval.
use crate::{Context, fs::digest, string};
use anyhow::{Context as _, Result, bail, ensure};
use base64::Engine as _;
use serde_json::{Value, json};
use std::time::Duration;

fn remote_ocr_url() -> Option<String> {
    std::env::var("OCTOS_OCR_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn remote_ocr_api_key() -> Option<String> {
    std::env::var("OCTOS_OCR_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn capabilities() -> Value {
    if remote_ocr_url().is_some() {
        json!({"available":true,"backend":"remote_paddleocr","python_required":false})
    } else if cfg!(target_os = "macos") {
        json!({"available":true,"backend":"apple_vision","python_required":false})
    } else {
        json!({"available":false,"backend":"unavailable","python_required":false})
    }
}

pub fn recognize(ctx: &Context, req: &Value) -> Result<Value> {
    let remote_url = remote_ocr_url();
    ensure!(
        remote_url.is_some() || cfg!(target_os = "macos"),
        "no OCR backend configured; set OCTOS_OCR_URL (and optional OCTOS_OCR_API_KEY) for remote PaddleOCR, or run on macOS for Apple Vision"
    );
    let input = string(req, "input")?;
    let bytes = ctx.read(input)?;
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()?;
    let (width, height) = reader.into_dimensions()?;
    ensure!(
        u64::from(width) * u64::from(height) <= 80_000_000,
        "OCR image exceeds 80 million pixels; crop first"
    );
    let languages: Vec<String> = match req.get("languages") {
        Some(v) => serde_json::from_value(v.clone())?,
        None => vec!["zh-Hans".into(), "en-US".into()],
    };
    ensure!(
        languages.len() <= 16 && languages.iter().all(|s| !s.is_empty() && s.len() <= 64),
        "invalid OCR languages"
    );
    // Re-encode a private snapshot so coordinates refer to raw unrotated pixels.
    let temp = tempfile::tempdir()?;
    let png = temp.path().join("pixels.png");
    image::load_from_memory(&bytes)?.save(&png)?;
    let (backend, detections) = if let Some(url) = remote_url {
        let png_bytes = std::fs::read(&png)?;
        let dets = remote_paddleocr(
            &url,
            remote_ocr_api_key().as_deref(),
            &png_bytes,
            width,
            height,
        )?;
        ("remote_paddleocr", dets)
    } else {
        #[cfg(target_os = "macos")]
        let dets = macos::recognize(&png, width, height, &languages)?;
        #[cfg(not(target_os = "macos"))]
        let dets: Vec<Value> = Vec::new();
        ("apple_vision", dets)
    };
    let result = json!({"schema_version":1,"backend":backend,"quality_approved":false,
        "image":{"path":ctx.path(input)?.strip_prefix(&ctx.root)?.to_string_lossy(),"sha256":digest(&bytes),"width_px":width,"height_px":height},
        "coordinate_space":{"origin":"top_left","units":"pixels","x_axis":"right","y_axis":"down","quad_order":"TL,TR,BR,BL"},
        "languages":languages,"detections":detections,
        "limitations":"OCR may miss, merge or misread stylized text. Reconcile against canonical copy and inspect both design and blank; confidence is recognition confidence, not layout accuracy."});
    if let Some(out) = req.get("output").and_then(Value::as_str) {
        ctx.write_json(out, &result)?;
    }
    Ok(result)
}

fn remote_paddleocr(
    url: &str,
    api_key: Option<&str>,
    png_bytes: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<Value>> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    let body = serde_json::to_string(&json!({
        "image_base64": format!("data:image/png;base64,{b64}")
    }))?;
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .build();
    let agent: ureq::Agent = config.into();
    let mut req = agent.post(url).header("Content-Type", "application/json");
    if let Some(key) = api_key {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    let mut resp = req
        .send(body.as_str())
        .with_context(|| format!("remote OCR POST `{url}` failed"))?;
    let raw = resp
        .body_mut()
        .read_to_string()
        .context("read remote OCR response body")?;
    let parsed: Value = serde_json::from_str(&raw).context("parse remote OCR response JSON")?;
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        bail!("remote OCR returned ok=false: {raw}");
    }
    let res_w = parsed["width"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(f64::from(width));
    let res_h = parsed["height"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(f64::from(height));
    let sx = f64::from(width) / res_w;
    let sy = f64::from(height) / res_h;

    let items = parsed["lines"]
        .as_array()
        .or_else(|| parsed["detections"].as_array())
        .ok_or_else(|| anyhow::anyhow!("remote OCR JSON missing `lines` array"))?;
    let mut found = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item["text"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let conf = item["rec_score"]
            .as_f64()
            .or_else(|| item["confidence"].as_f64())
            .or_else(|| item["det_score"].as_f64())
            .unwrap_or(1.0);
        if let Some(quad_arr) = item["quad"].as_array().filter(|q| q.len() == 4) {
            let mut quad = [[0.0f64; 2]; 4];
            let mut ok = true;
            for (i, pt) in quad_arr.iter().enumerate() {
                let Some(arr) = pt.as_array().filter(|p| p.len() >= 2) else {
                    ok = false;
                    break;
                };
                let (Some(x), Some(y)) = (arr[0].as_f64(), arr[1].as_f64()) else {
                    ok = false;
                    break;
                };
                if !x.is_finite() || !y.is_finite() {
                    ok = false;
                    break;
                }
                quad[i] = [x * sx, y * sy];
            }
            if !ok {
                continue;
            }
            let minx = quad.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
            let miny = quad.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
            let maxx = quad.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max);
            let maxy = quad.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
            if maxx <= minx || maxy <= miny {
                continue;
            }
            found.push(json!({
                "text": text,
                "confidence": conf,
                "box": [minx, miny, maxx - minx, maxy - miny],
                "quad": quad,
                "geometry_source": "remote_paddleocr"
            }));
        } else if let Some(b) = item["box"].as_array().filter(|a| a.len() == 4) {
            let (Some(x), Some(y), Some(w), Some(h)) =
                (b[0].as_f64(), b[1].as_f64(), b[2].as_f64(), b[3].as_f64())
            else {
                continue;
            };
            if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
                continue;
            }
            let (bx, by, bw, bh) = (x * sx, y * sy, w * sx, h * sy);
            found.push(json!({
                "text": text,
                "confidence": conf,
                "box": [bx, by, bw, bh],
                "quad": [[bx, by], [bx + bw, by], [bx + bw, by + bh], [bx, by + bh]],
                "geometry_source": "remote_paddleocr"
            }));
        }
    }
    Ok(found)
}

#[cfg(target_os = "macos")]
fn pixel_quad(points: [[f64; 2]; 4], width: u32, height: u32) -> Result<([[f64; 2]; 4], [f64; 4])> {
    ensure!(
        points.iter().flatten().all(|n| n.is_finite()),
        "invalid OCR geometry"
    );
    let q = points.map(|[x, y]| [x * f64::from(width), (1.0 - y) * f64::from(height)]);
    let minx = q.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
    let miny = q.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
    let maxx = q.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max);
    let maxy = q.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
    Ok((q, [minx, miny, maxx - minx, maxy - miny]))
}

// The only unsafe code is the typed Objective-C framework boundary. No raw
// pointers escape and all returned objects stay retained for the sync request.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos {
    use super::*;
    use objc2::AnyThread;
    use objc2_foundation::{NSArray, NSDictionary, NSString, NSURL};
    use objc2_vision::{
        VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
    };

    pub(super) fn recognize(
        path: &std::path::Path,
        width: u32,
        height: u32,
        languages: &[String],
    ) -> Result<Vec<Value>> {
        objc2::rc::autoreleasepool(|_| {
            let url = NSURL::fileURLWithPath(&NSString::from_str(
                path.to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF8 OCR snapshot path"))?,
            ));
            // SAFETY: empty options contain no incorrectly typed values; the
            // private PNG remains immutable until synchronous perform returns.
            let handler = unsafe {
                VNImageRequestHandler::initWithURL_options(
                    VNImageRequestHandler::alloc(),
                    &url,
                    &NSDictionary::new(),
                )
            };
            let request = VNRecognizeTextRequest::new();
            request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
            request.setUsesLanguageCorrection(false);
            let langs: Vec<_> = languages.iter().map(|s| NSString::from_str(s)).collect();
            request.setRecognitionLanguages(&NSArray::from_retained_slice(&langs));
            let base: &VNRequest = &request;
            handler
                .performRequests_error(&NSArray::from_slice(&[base]))
                .map_err(|e| anyhow::anyhow!("Vision OCR: {e}"))?;
            let mut found = Vec::new();
            if let Some(observations) = request.results() {
                for i in 0..observations.count() {
                    let observation = observations.objectAtIndex(i);
                    let candidates = observation.topCandidates(1);
                    let Some(candidate) = candidates.firstObject() else {
                        continue;
                    };
                    // SAFETY: these are value getters on a retained rectangle
                    // observation returned by Vision for this request.
                    let points = unsafe {
                        [
                            observation.topLeft(),
                            observation.topRight(),
                            observation.bottomRight(),
                            observation.bottomLeft(),
                        ]
                    };
                    let (quad, bbox) = pixel_quad(points.map(|p| [p.x, p.y]), width, height)?;
                    found.push(json!({"text":candidate.string().to_string(),"confidence":candidate.confidence(),"box":bbox,"quad":quad,"geometry_source":"vision_text_observation"}));
                }
            }
            Ok(found)
        })
    }
}
