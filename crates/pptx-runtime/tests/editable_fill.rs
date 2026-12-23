use octos_pptx::Context;
use serde_json::json;

#[test]
fn editable_fill_survives_the_text_hidden_copy() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context::new(dir.path()).unwrap();
    image::RgbImage::from_pixel(160, 90, image::Rgb([240, 240, 240]))
        .save(dir.path().join("art.png"))
        .unwrap();
    let spec = json!({
        "schema_version":1,"canvas":{"width_px":160,"height_px":90,"width_in":8,"height_in":4.5},
        "styles":{"label":{"font":"Inter","size_pt":14}},
        "pages":[{"id":"one","background":"art.png","copy":{"label":"Test label"},
          "native_shapes":[{"id":"underlay","preset":"roundRect","box":[5,10,80,30],"color":"4378A2"}],
          "texts":[{"id":"label","text":"Test label","style":"label","box":[8,11,75,27]}]}]
    });
    ctx.write_json("spec.json", &spec).unwrap();
    ctx.execute(json!({"action":"build","spec":"spec.json","output":"out"}))
        .unwrap();
    for (filename, text_visible) in [("editable.pptx", true), ("blank.pptx", false)] {
        let bytes = std::fs::read(dir.path().join("out").join(filename)).unwrap();
        let (deck, damage) = deckcraft_engine::cmd::file::open_checked(filename, &bytes).unwrap();
        assert!(damage.is_empty());
        let shapes = &deck.slides[0].shapes;
        let shape = shapes
            .iter()
            .find(|s| s.name == "octos:shape:underlay")
            .unwrap();
        assert_eq!(shape.geom.preset_name(), Some("roundRect"));
        assert!(matches!(
            shape.fill,
            Some(deckcraft_engine::model::Fill::Solid { .. })
        ));
        assert_eq!(
            shapes.iter().any(|s| s.name == "octos:text:label"),
            text_visible
        );
    }
}

#[test]
fn rich_text_runs_and_custom_vector_path_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context::new(dir.path()).unwrap();
    image::RgbImage::from_pixel(320, 180, image::Rgb([248, 248, 248]))
        .save(dir.path().join("canvas.png"))
        .unwrap();
    let spec = json!({
        "schema_version": 1,
        "canvas": {"width_px": 320, "height_px": 180, "width_in": 10, "height_in": 5.625},
        "styles": {"body": {"font": "Noto Sans SC", "size_pt": 14, "color": "1A1A1A"}},
        "pages": [{
            "id": "p1",
            "background": "canvas.png",
            "copy": {"t1": "AAIF vs OAOSF"},
            "native_shapes": [{
                "id": "conn1",
                "box": [20, 20, 120, 60],
                "color": "none",
                "border_color": "C49732",
                "border_pt": 1.5,
                "dash": "dash",
                "tail_end": "triangle",
                "path": "M 0 0 L 80 0 L 120 60"
            }],
            "texts": [{
                "id": "t1",
                "text": "AAIF vs OAOSF",
                "style": "body",
                "box": [20, 100, 260, 40],
                "runs": [
                    {"text": "AAIF", "color": "C49732", "bold": true},
                    {"text": " vs ", "color": "1A1A1A"},
                    {"text": "OAOSF", "color": "C49732", "bold": true}
                ]
            }]
        }]
    });
    ctx.write_json("spec.json", &spec).unwrap();
    ctx.execute(json!({"action": "build", "spec": "spec.json", "output": "out"}))
        .unwrap();
    let bytes = std::fs::read(dir.path().join("out/editable.pptx")).unwrap();
    let (deck, damage) =
        deckcraft_engine::cmd::file::open_checked("editable.pptx", &bytes).unwrap();
    assert!(damage.is_empty());
    let conn = deck.slides[0]
        .shapes
        .iter()
        .find(|s| s.name == "octos:shape:conn1")
        .unwrap();
    assert!(matches!(
        conn.geom,
        deckcraft_engine::model::Geom::Custom { .. }
    ));
    assert!(matches!(
        conn.fill,
        Some(deckcraft_engine::model::Fill::None)
    ));
    let txt = deck.slides[0]
        .shapes
        .iter()
        .find(|s| s.name == "octos:text:t1")
        .unwrap();
    assert_eq!(txt.text.as_ref().unwrap().paragraphs[0].runs.len(), 3);
}

#[test]
fn vectorcraft_trace_and_artwork_vectorize_emit_native_custgeom_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context::new(dir.path()).unwrap();

    // Draw a crisp 2-color flat emblem (gold square + navy inner circle on white background).
    let mut img = image::RgbImage::from_pixel(160, 160, image::Rgb([255, 255, 255]));
    for y in 20..140 {
        for x in 20..140 {
            let dx = x as f64 - 80.0;
            let dy = y as f64 - 80.0;
            let col = if dx * dx + dy * dy <= 32.0 * 32.0 {
                image::Rgb([20, 35, 70])
            } else {
                image::Rgb([196, 151, 50])
            };
            img.put_pixel(x, y, col);
        }
    }
    img.save(dir.path().join("emblem.png")).unwrap();
    image::RgbImage::from_pixel(320, 180, image::Rgb([248, 248, 248]))
        .save(dir.path().join("bg.png"))
        .unwrap();

    // 1. Standalone `trace_vectors` action
    let traced = ctx
        .execute(json!({
            "action": "trace_vectors",
            "input": "emblem.png",
            "canvas_box": [40, 20, 140, 140],
            "mode": "color",
            "colors": 4,
            "ignore_white": true
        }))
        .unwrap();
    assert_eq!(traced["engine"], "vtracer");
    let emitted = traced["emitted_shapes"].as_u64().unwrap();
    assert!(
        emitted >= 2,
        "expected >=2 traced vector shapes, got {traced}"
    );

    // 2. Integrated `artwork_layers[].vectorize: true` in DeckCraft `build`
    let spec = json!({
        "schema_version": 1,
        "canvas": {"width_px": 320, "height_px": 180, "width_in": 10, "height_in": 5.625},
        "styles": {"h1": {"font": "Noto Sans SC", "size_pt": 18, "color": "1A1A1A"}},
        "pages": [{
            "id": "p1",
            "background": "bg.png",
            "copy": {"t1": "Vector Emblem"},
            "artwork_layers": [{
                "id": "icon1",
                "image": "emblem.png",
                "box": [20, 15, 140, 140],
                "basis": "flat emblem vectorized via vectorcraft-trace",
                "vectorize": true
            }],
            "texts": [{
                "id": "t1",
                "text": "Vector Emblem",
                "style": "h1",
                "box": [180, 70, 120, 40]
            }]
        }]
    });
    ctx.write_json("spec.json", &spec).unwrap();
    ctx.execute(json!({"action": "build", "spec": "spec.json", "output": "out"}))
        .unwrap();

    let bytes = std::fs::read(dir.path().join("out/editable.pptx")).unwrap();
    let (deck, damage) =
        deckcraft_engine::cmd::file::open_checked("editable.pptx", &bytes).unwrap();
    assert!(damage.is_empty());
    let vec_shapes: Vec<_> = deck.slides[0]
        .shapes
        .iter()
        .filter(|s| {
            s.name.starts_with("octos:shape:vec_icon1-")
                && matches!(s.geom, deckcraft_engine::model::Geom::Custom { .. })
        })
        .collect();
    assert!(
        vec_shapes.len() >= 2,
        "expected >=2 native a:custGeom vector shapes from vectorize:true"
    );
    // Ensure NO raster picture was emitted for the vectorized artwork layer.
    assert!(
        !deck.slides[0]
            .shapes
            .iter()
            .any(|s| s.name == "octos:artwork-layer:icon1")
    );
}

#[test]
fn restyle_extracts_manuscript_and_preserves_text_runs_and_speaker_notes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context::new(dir.path()).unwrap();
    image::RgbImage::from_pixel(320, 180, image::Rgb([240, 240, 240]))
        .save(dir.path().join("orig-bg.png"))
        .unwrap();
    image::RgbImage::from_pixel(320, 180, image::Rgb([248, 246, 241]))
        .save(dir.path().join("new-bg.png"))
        .unwrap();

    let src_spec = json!({
        "schema_version": 1,
        "canvas": {"width_px": 320, "height_px": 180, "width_in": 10, "height_in": 5.625},
        "styles": {"body": {"font": "Noto Sans SC", "size_pt": 14, "color": "1A1A1A"}},
        "pages": [{
            "id": "p1",
            "background": "orig-bg.png",
            "copy": {"t1": "Alpha Beta"},
            "notes": "Verbatim speaker notes for slide 1.",
            "texts": [{
                "id": "t1",
                "text": "Alpha Beta",
                "style": "body",
                "box": [20, 20, 260, 40],
                "runs": [
                    {"text": "Alpha", "bold": true},
                    {"text": " Beta", "bold": false}
                ]
            }]
        }]
    });
    ctx.write_json("src.json", &src_spec).unwrap();
    ctx.execute(json!({"action": "build", "spec": "src.json", "output": "src-out"}))
        .unwrap();

    // 1. Extract manuscript
    let ms = ctx
        .execute(json!({
            "action": "extract_manuscript",
            "input": "src-out/editable.pptx",
            "output": "manuscript.json"
        }))
        .unwrap();
    assert_eq!(ms["slide_count"], 1);
    assert_eq!(ms["notes_slides"], 1);
    assert_eq!(
        ms["slides"][0]["notes"],
        "Verbatim speaker notes for slide 1."
    );
    let sh_idx = ms["slides"][0]["texts"][0]["shape_index"].as_u64().unwrap();

    // 2. Restyle with replacement background + emphasis color + native accent bar
    let restyle_spec = json!({
        "units": "pt",
        "strict_text_preservation": true,
        "slides": [{
            "slide_index": 1,
            "background": "new-bg.png",
            "shapes": [{
                "id": "accent",
                "preset": "rect",
                "box": [24, 30, 6, 44],
                "color": "C49732",
                "z": -5
            }],
            "texts": [{
                "shape_index": sh_idx,
                "box": [40, 30, 400, 44],
                "size_pt": 22,
                "color": "222222",
                "emphasis_color": "B8860B",
                "font": "Noto Sans SC"
            }]
        }]
    });
    ctx.write_json("restyle.json", &restyle_spec).unwrap();
    let res = ctx
        .execute(json!({
            "action": "restyle",
            "source": "src-out/editable.pptx",
            "spec": "restyle.json",
            "output": "restyled.pptx",
            "blank_output": "restyled-blank.pptx",
            "render_dir": "restyled-rendered",
            "width": 640
        }))
        .unwrap();
    assert_eq!(res["status"], "restyled");
    assert_eq!(res["preserved_text_boxes"], 1);
    assert_eq!(res["preserved_notes_slides"], 1);

    // Reopen restyled PPTX and confirm runs + speaker notes + native shape survived intact.
    let bytes = std::fs::read(dir.path().join("restyled.pptx")).unwrap();
    let (deck, damage) =
        deckcraft_engine::cmd::file::open_checked("restyled.pptx", &bytes).unwrap();
    assert!(damage.is_empty());
    assert_eq!(
        deck.slides[0].notes.text(),
        "Verbatim speaker notes for slide 1."
    );
    let txt_shape = deck.slides[0]
        .shapes
        .iter()
        .find(|s| s.name.starts_with("octos:text:"))
        .unwrap();
    assert_eq!(txt_shape.text.as_ref().unwrap().text(), "Alpha Beta");
    assert_eq!(txt_shape.text.as_ref().unwrap().paragraphs[0].runs.len(), 2);
    assert!(dir.path().join("restyled-rendered/slide-001.png").is_file());
}

#[test]
fn vector_trace_auto_strips_tinted_paper_bg_and_reports_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context::new(dir.path()).unwrap();
    // Warm KDN paper background (#F2F0ED) with two distinct solid badges.
    let mut img = image::RgbImage::from_pixel(160, 100, image::Rgb([0xF2, 0xF0, 0xED]));
    for y in 20..80 {
        for x in 20..70 {
            img.put_pixel(x, y, image::Rgb([0x42, 0x5D, 0x64]));
        }
        for x in 90..140 {
            img.put_pixel(x, y, image::Rgb([0x86, 0x53, 0x4A]));
        }
    }
    img.save(dir.path().join("warm-icon.png")).unwrap();

    // Auto edge background sampling drops #F2F0ED without explicit ignore_color.
    let full = ctx
        .execute(json!({
            "action": "trace_vectors",
            "input": "warm-icon.png",
            "colors": 4
        }))
        .unwrap();
    assert_eq!(full["truncated_paths"], 0);
    let palette: Vec<&str> = full["palette"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(
        !palette.contains(&"F2F0ED"),
        "tinted paper bg must be auto-stripped: {palette:?}"
    );
    assert!(full["emitted_shapes"].as_u64().unwrap() >= 2);

    // Tight max_shapes=1 reports non-zero truncated_paths instead of silently dropping shapes.
    let capped = ctx
        .execute(json!({
            "action": "trace_vectors",
            "input": "warm-icon.png",
            "colors": 4,
            "max_shapes": 1
        }))
        .unwrap();
    assert_eq!(capped["emitted_shapes"], 1);
    assert!(
        capped["truncated_paths"].as_u64().unwrap() >= 1,
        "expected truncated_paths >= 1: {capped}"
    );
}
