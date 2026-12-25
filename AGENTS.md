# Working in `octos-office`

Standalone pure-Rust Office & native DeckCraft PPTX CLI + MCP server for Octos.

## Build and test

```bash
source scripts/prepare-pptx-fonts.sh   # sets CRAFT_FONTS_DIR + CRAFT_FONTS_REQUIRED=1
cargo +1.97.1 fmt --all -- --check
cargo +1.97.1 clippy --workspace --all-targets -- -D warnings
cargo +1.97.1 test --workspace
cargo +1.97.1 build --release --bin octos-office
```

## Architecture

- `crates/pptx-runtime/`: Embedded pure-Rust DeckCraft PPTX engine (`deckcraft-engine`, `deckcraft-text`, `deckcraft-pptx`, `deckcraft-mcp`), native PNG renderer, Apple Vision OCR (macOS), native QA, and per-page review/assembly gates.
- `crates/designcraft-runtime/`: Embedded pure-Rust headless DesignCraft editorial engine (`designcraft-engine`, `designcraft-render`, `designcraft-pdf`, `designcraft-doc`), PDF/X-4 & IDML export, workspace `AutomationRoots` confinement, automatic overset/preflight/font/bounds audits, and pure-Rust `review_sheet` / cropped `inspect` visual previews.
- `src/pptx_bridge.rs` & `src/designcraft_bridge.rs`: Run `pptx_tool` and `designcraft_tool` on 16 MiB-stack worker threads with panic isolation and attach `model_media` previews as MCP `Content::Image` blocks.
- `src/workflow.rs`: Generic 3-verb MCP `workflow_driver` (`op: prepare | next | finalize`) consumed by `octos-harness`'s `workflow_run`.
- `src/pptx_packed.rs`: Default **Packed v2 single-turn mode** for `workflow: "pptx_editable"` — precomputes compact 1376px JPEG previews, Apple Vision OCR + ink color sampling, per-page input excerpts, and an auto-fitted OCR draft render in pure Rust (`prepare`), then drives stateless single-turn delta-patch Maker, Independent Reviewer, and Arbitrator jobs (`attachments`, `allowed_tools: []`, `fresh_session: true`, `effort: "low"`, `output_path`) while executing `cycle` / `page_review_submit` / `page_repair_decide` deterministically in Rust.
- `src/pptx_restyle.rs`: Lossless `workflow: "pptx_restyle"` driver preserving exact source text runs and speaker notes, defaulting to pure-Rust **Code-Driven (`"mode": "code"`)** execution (`restyle_sdk.rs` + `rustc --edition 2024` + `blank_clusters` + `compare_jpg` + strict geometry/blank-plate audits + `verify_restyle`), with `"mode": "json"` as opt-in legacy mode.
- `skills/pptx/`, `skills/designcraft-editorial/`, and `SKILL.md`: Installed automatically by `octos ext install office` into `~/.octos/skills/` so runtime agents discover `workflow_run`, `mcp__office__pptx_tool`, and `mcp__office__designcraft_tool`.

## Adding New Domain Workflows (e.g. `xlsx_model`, `docx_report`)

Add a new branch in `src/workflow.rs::dispatch` alongside `"pptx_editable"` implementing `prepare` / `next` / `finalize` (preferring the packed single-turn pattern: deterministic prep & build/verify in Rust + single-turn multimodal/JSON Maker & independent Reviewer). No changes to `octos` core crates are needed.
