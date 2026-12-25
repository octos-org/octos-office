# octos-office

Standalone **CLI + MCP Server** (stdio + HTTP) for **DOCX**, **XLSX**, **native DeckCraft PPTX**, and **native DesignCraft editorial publishing** (broadsheets, magazines, PDF/X-4, InDesign IDML) for [Octos](https://github.com/octos-org/octos).

- **Pure Rust, zero Python/Node/LibreOffice**: links DeckCraft (`deckcraft-engine`, `deckcraft-text`, `deckcraft-pptx`, `deckcraft-mcp`) AND DesignCraft (`designcraft-engine`, `designcraft-render`, `designcraft-pdf`, `designcraft-doc` @ `v0.23.0`) directly in-process for native PPTX slides, print-grade multi-column broadsheet/magazine layout, PDF/X-4 & IDML export, `vello_cpu` PNG rendering, and Apple Vision OCR on macOS.
- **Native MCP image return**: both `pptx_tool` and `designcraft_tool` convert `model_media` previews (`review-overview.jpg`, `review_sheet`, `inspect`) directly into MCP `Content::Image` blocks for vision models.
- **Generic workflow driver**: exposes `workflow_driver` (`op: prepare | next | finalize`) for `octos-harness`'s domain-agnostic `workflow_run` loop (`workflow: "pptx_editable"`, plus `workflow: "pptx_restyle"` defaulting to pure-Rust `code` mode via `restyle_sdk.rs` + `rustc` with strict geometry/blank-plate audits, side-by-side `compare_jpg`, and verbatim `verify_restyle`).
- **Bundled fonts for release builds**: source `scripts/prepare-pptx-fonts.sh` before `cargo build --release` (done automatically by `octos ext install office`).

## Install & Attach to Octos

```bash
octos ext install office
```

Or build from source:

```bash
source scripts/prepare-pptx-fonts.sh
cargo install --path . --locked --force
octos mcp add office -- octos-office mcp
```

## CLI Usage

```bash
# Run MCP server (stdio default, or HTTP POST /mcp)
octos-office mcp
octos-office mcp --http 127.0.0.1:8094

# Direct native DeckCraft PPTX JSON stdin/stdout interface (parity with octos-pptx)
echo '{"action":"doctor"}' | octos-office pptx-tool

# Direct native DesignCraft editorial publishing JSON stdin/stdout interface
echo '{"action":"doctor"}' | octos-office designcraft-tool

# Direct DeckCraft headless MCP server over stdio
octos-office deckcraft-mcp

# Emit the zero-dependency Edition 2024 pure-Rust restyle SDK
octos-office restyle-sdk restyle_sdk.rs

# Simple OOXML creation / extraction / unpack / pack
octos-office create spec.json
octos-office extract report.docx
octos-office unpack deck.pptx ./deck-unpacked
octos-office pack ./deck-unpacked deck-edited.pptx
octos-office fonts
```

## MCP Tools

| Tool | Description |
|---|---|
| `designcraft_tool` | Full native DesignCraft editorial & print publishing: headless `.dcs` `build` → `.designcraft` / `PDF/X-4` / `.idml` with automatic overset/preflight/font/bounds/PDF-X audits, `vello_cpu` PNG `render`, pure-Rust `review_sheet` contact sheets, and cropped `inspect` (returned directly as MCP images) |
| `pptx_tool` | Full native DeckCraft PPTX authoring, PNG rendering, OCR, layout/fit/patch, native QA, `restyle` (with `compare_jpg`, `opaque_artwork_covers`, `text_overflow`, `shape_hits_text`), `blank_clusters`, `ruler_preview`, `contact_sheet`, `verify_restyle`, `combine_restyle`, `restyle_sdk`, `review_sheet` / `review_pack` (with MCP image return), and per-page gates |
| `workflow_driver` | Generic 3-verb (`prepare` / `next` / `finalize`) workflow driver consumed by `octos-harness`'s `workflow_run` (`workflow: "pptx_editable"` and `workflow: "pptx_restyle"` with default pure-Rust `code` mode or `"mode": "json"`) |
| `office_create_docx` | Generate `.docx` (title, paragraphs, tables, images) |
| `office_create_xlsx` | Generate `.xlsx` (sheets, typed values, formulas, styles) |
| `office_create_pptx` | Generate simple 16:9 `.pptx` (titles, bullets, optional image) |
| `office_extract` | Extract text from `.docx`, `.xlsx`, or `.pptx` |
| `office_unpack` | Safely unpack an OOXML archive to a directory |
| `office_pack` | Pack a directory back into an OOXML archive |
