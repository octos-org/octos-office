---
name: office
description: Standalone Office & Native DeckCraft PPTX CLI and MCP server for creating, editing, rendering, reviewing, extracting, unpacking, and repacking DOCX, XLSX, and PPTX documents.
---

# Office & PPTX Skill (`octos-office`)

Attach this MCP server (or invoke `octos-office`) when an agent needs to create, edit, render, inspect, review, or extract `.docx`, `.xlsx`, or `.pptx` documents.

## Tools

- `mcp__office__pptx_tool` — Full Rust-native DeckCraft PPTX authoring, PNG slide rendering, Apple Vision OCR (macOS), layout/fit/patch, lossless `restyle` (with `compare_jpg`, `blank_clusters`, `ruler_preview`, `contact_sheet`, `verify_restyle`, `combine_restyle`, `restyle_sdk`, and strict geometry/artwork-cover audits), native QA gates, `review_sheet`/`review_pack` visual comparison sheets (returned directly as MCP images), and per-page review/assembly gates. No Python, Node, or LibreOffice required. Load the companion `pptx` skill (`skills/pptx/SKILL.md`) and its `references/` for full production and visual-review procedures.
- `workflow_run` (`workflow: "pptx_editable"` or `workflow: "pptx_restyle"`) — Verified multi-role workflow orchestration backed by `octos-office`'s `workflow_driver`. `pptx_editable` defaults to fast **direct / packed** single-turn execution; `pptx_restyle` defaults to pure-Rust **Code-Driven (`"mode": "code"`)** execution (`restyle_sdk.rs` + `rustc` + `compare_jpg` + strict pure-Rust audits + verbatim `verify_restyle`, with `"mode": "json"` available as legacy opt-in).
- `mcp__office__office_create_docx` — Create a `.docx` document with title, paragraphs, tables, and optional embedded images.
- `mcp__office__office_create_xlsx` — Create an `.xlsx` workbook with multiple sheets, typed cells, formulas, bold text, fill colors, and number formats.
- `mcp__office__office_create_pptx` — Create a simple 16:9 `.pptx` presentation with titles, bullets, and optional PNG/JPEG images. (For rich layouts, visual reconstruction, or slide rendering/review, use `mcp__office__pptx_tool`.)
- `mcp__office__office_extract` — Extract readable text from an existing `.docx`, `.xlsx`, or `.pptx` file.
- `mcp__office__office_unpack` — Unpack an OOXML archive (`.docx`/`.xlsx`/`.pptx`) into a directory with zip-bomb and path-traversal protection.
- `mcp__office__office_pack` — Repack an unpacked OOXML directory into a valid `.docx`/`.xlsx`/`.pptx` file.
