---
name: wordcraft
description: Pure-Rust WordCraft document authoring, conversion (.docx/.doc/.odt/.rtf/.md/.html/.pdf), layout inspection, and visual page PNG/contact-sheet rendering via `wordcraft_tool`.
---

# WordCraft Document Skill

Use `wordcraft_tool` (MCP tool provided by `octos-office`) for every Word document task involving `.docx`, `.docm`, `.doc`, `.odt`, `.rtf`, or Markdown/HTML-to-DOCX/PDF publishing. Never use Python (`python-docx`) or LibreOffice when `wordcraft_tool` is available.

## Core Workflow

1. **Inspect existing documents**:
   - `{ "action": "inspect", "path": "contract.docx" }` → page count, paragraph/word count, layout summary, and extracted plain text.
2. **Author richly formatted Word documents in one call**:
   - Pass structured `markdown` or `html` (or `open` an existing `.docx`) plus optional `steps` (`page.margins`, `insert.header`, `insert.footer`, `insert.pageNumber`, `design.theme`, etc.), `save: "out/report.docx"`, `export_pdf: "out/report.pdf"`, and `gallery: "out/preview.jpg"`.
   - The `gallery` contact sheet is returned inline as an MCP image so you can visually verify typography, page breaks, margins, and tables before delivering.
3. **Convert cleanly between formats**:
   - `{ "action": "convert", "input": "draft.md", "output": "final.docx" }` or `.docx` → `.pdf` / `.md` / `.html` / `.rtf` / `.odt`.
