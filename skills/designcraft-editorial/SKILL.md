---
name: designcraft-editorial
description: "Author, compile, preflight, visually verify, and export print-grade multi-page newspapers, NYT broadsheets, magazines, and investigative print reports to PDF/X-4, Adobe InDesign IDML, native .designcraft, and PNG pages using octos-office's built-in pure-Rust mcp__office__designcraft_tool."
---

# DesignCraft Editorial Publishing (`mcp__office__designcraft_tool`)

Use this skill whenever the user asks to produce a **newspaper, broadsheet (e.g., New York Times Broadsheet), tabloid, magazine, or print-grade multi-column editorial publication**.

> **Zero External Dependencies:** Everything runs in-process inside `octos-office` via `mcp__office__designcraft_tool` (pure-Rust `designcraft-engine` + `vello_cpu` renderer + `designcraft-pdf` PDF/X-4 validator + pure-Rust `image` contact-sheet/crop visual previews). Do **NOT** require Python Pillow, LibreOffice, or an external `designcraft-cli` binary.

## Tool Actions (`mcp__office__designcraft_tool`)

1. **`doctor`** — Run FIRST! Reports exact installed/bundled CJK & Latin fonts (`probed_fonts.exact` vs `missing_or_fallback`) in your actual runtime environment so you never guess an unavailable font.
2. **`commands` / `describe`** — Inspect any `.dcs` command's exact JSON parameter schema (`{"action": "describe", "command": "table.setCell"}`).
3. **`build`** — Single-shot compile + export + full machine audit + PNG rendering + pure-Rust gallery JPEG (returned directly as an inline MCP image!):
   ```json
   {
     "action": "build",
     "script_path": "work/issue.dcs",
     "save": "output/issue.designcraft",
     "export_pdf": "output/issue.pdf",
     "export_idml": "output/issue.idml",
     "render_dir": "output/pages",
     "scale": 1.6,
     "gallery": "output/issue-gallery.jpg",
     "gallery_columns": 3,
     "min_ppi": 100
   }
   ```
   `build` automatically audits and returns:
   - `failedIndex` / `completed` / `total_steps`
   - `audit.stories`: `overset_count` & exact per-story overset previews across **every** story
   - `audit.preflight`: `errors`, `warnings`, `issues`
   - `audit.fonts`: `exact`, `missing_count`, `total_chars`
   - `audit.bounds`: `out_of_bounds_count` (catches any frame/table extending past the right or bottom page edge!)
   - `pdf_validation`: `PDF/X-4` `valid`, `issues`, `warnings`
   - `model_media`: compact inline JPEG of `gallery` returned directly in your MCP response!
4. **`review_sheet`** — Compose rendered PNGs (`inputs: [...]`) or a `.designcraft` file (`input`) into a pure-Rust contact-sheet JPEG and return it inline.
5. **`inspect`** — Inspect any full page (`path: "output/pages/page-002.png"`) or normalized `[x0, y0, x1, y1]` zoom crop (`crop: [0.65, 0.15, 1.0, 0.65]`) directly as an inline MCP image.
6. **`render` / `validate_pdf`** — Render pages on demand from `.designcraft` or validate any `.pdf` against PDF/X-4 / PDF/X-1a.

## Mandatory Hard Rules (Battle-Tested on CJK + Print)

1. **Always Run `doctor` First & Use Only `exact` Fonts:**
   - Check `probed_fonts.exact`. On macOS sandboxes where `~/Library/Fonts` is hidden, use system fonts (`Songti SC` `Regular`/`Bold`/`Black`, `PingFang SC` `Regular`/`Semibold`, `Georgia` `Bold`). When bundled/user fonts are visible, `Source Han Serif SC` + `Source Han Sans SC` + `Georgia` work cleanly.
2. **Override `[Basic Paragraph]` Immediately After `file.new`:**
   - Default `[Basic Paragraph]` uses Latin-only `Source Serif 4`, causing tofu boxes in default table cells and unstyled frames. Edit `[Basic Paragraph]` to your exact CJK serif font right after `file.new`.
3. **UTF-8 Byte Offsets for `text.select`:**
   - `anchor` and `focus` in `text.select` are **UTF-8 byte offsets** (`len(s.encode("utf-8"))`), NOT character counts!
4. **CMYK Swatches Only for `intent: "print"`:**
   - Define every swatch with `{"c": 0..100, "m": 0..100, "y": 0..100, "k": 0..100}` so `preflight.warnings == 0` and `PDF/X-4 valid == true`.
5. **Narrow CJK Columns (`~123 pt`) with Mixed Latin/Numbers:**
   - Use `"align": "left"`, `"opticalMargin": true`, and insert `\u200b` break hints after `/`, `–`, `—`, `→` (in Python `re.sub`: `"\\1\u200b"`, never raw `r"\1\u200b"`). Never use hard `leftJustified` with tight `wordSpaceMax` on narrow mixed CJK columns.
   - For 3-line CJK drop caps (`dropCapLines: 3`), start the lead paragraph with a solid multi-stroke character (never single-stroke `一`).
6. **Table Width Integrity:**
   - Always normalize `col_widths` so `sum(col_widths) == round(x1 - x0, 2)` and pass exact `width: round(x1 - x0, 2)` to `table.insert` — never let right-rail tables clip past the right margin!
7. **Borderless 16:9 Editorial Artwork:**
   - Set graphic frame stroke to `"[None]"` (`weight: 0`), match frame height to `(x1 - x0) * 9 / 16`, and call `object.fit {"mode": "fillProportionally"}`. Never embed text or empty boxes inside artwork.

## Mandatory Production & Visual Polish Loop

1. Run `doctor` → read source material → plan page architecture (headline, centerpiece artwork, 4-col story with drop cap + pull quote, KPI/fact-check rail, horizontal-rule data tables).
2. Prepare bespoke text-free 16:9 editorial illustrations (using available image generation tools or supplied assets) and visually inspect them via `inspect` / `review_sheet` before placement.
3. Generate `.dcs` script and call `mcp__office__designcraft_tool` (`action: "build"`, with `save`, `export_pdf`, `export_idml`, `render_dir`, `gallery`).
4. Enforce **zero-defect machine gates**: `failedIndex == null`, `audit.stories.overset_count == 0`, `audit.preflight.errors == 0 && warnings == 0`, `audit.fonts.missing_count == 0`, `audit.bounds.out_of_bounds_count == 0`, `pdf_validation.valid == true`.
5. Visually examine the returned gallery AND call `inspect` on **every individual rendered page** (zooming into right-rail tables & pull quotes when dense) against `references/visual-review-rubric.md`. Fix every layout void, clipped column, or typographic flaw and re-`build` until every page is print-ready.

## References

- [references/dcs-commands.md](references/dcs-commands.md) — Verified `.dcs` command syntax, `$idx.id`/`$idx.story` chaining, tables, text wrap, drop caps.
- [references/cjk-print-rules.md](references/cjk-print-rules.md) — CJK typography, byte offsets, CMYK print swatches, zero-tofu/zero-river rules.
- [references/nyt-broadsheet.md](references/nyt-broadsheet.md) — Authentic New York Times 6-column 864×1440 pt Broadsheet grid, CMYK palette, and typographic scale.
- [references/visual-review-rubric.md](references/visual-review-rubric.md) — 8-gate print editorial visual QA checklist.
