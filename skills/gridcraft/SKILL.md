---
name: gridcraft
description: Pure-Rust GridCraft spreadsheet authoring, Excel formula recalculation, formula error auditing, and XLSX/CSV/HTML/PDF export via `gridcraft_tool`.
---

# GridCraft Spreadsheet Skill

Use `gridcraft_tool` (MCP tool provided by `octos-office`) for every spreadsheet task involving `.xlsx`, `.xlsm`, `.xls`, `.ods`, `.csv`, `.tsv`, or financial/data modeling. Never use Python (`openpyxl`/`pandas`) or LibreOffice to author or recalculate workbooks when `gridcraft_tool` is available.

## Core Workflow

1. **Inspect or read existing files first**:
   - `{ "action": "inspect", "path": "data.xlsx" }` → sheet list, cell/formula counts, and full formula error audit (`#REF!`, `#DIV/0!`, `#VALUE!`, `#NAME?`, `#N/A`).
   - `{ "action": "read", "path": "data.xlsx", "sheet": "Summary", "range": "A1:H30", "markdown": true }` → formatted values and Markdown table.
2. **Build or edit with live formulas**:
   - Always write real Excel formulas (`=SUM(B2:B13)`, `=XLOOKUP(...)`, `=NPV(...)`) rather than hard-coded totals.
   - Use `sheets` for clean tabular data + formulas, and `steps` for styling (`home.numberFormat`, `home.fillColor`, `home.borders`, `view.freezePanes`, `insert.chart`, `data.autoFilter`, etc.).
   - Discover any command schema with `{ "action": "commands", "filter": "chart" }` and `{ "action": "describe", "command": "insert.chart" }`.
3. **Verify zero formula errors**:
   - Check `audit.clean == true` and `audit.error_count == 0` in the `build` response before delivering the `.xlsx` or `.pdf`.
