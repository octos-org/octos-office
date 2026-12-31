---
name: pdfcraft
description: Pure-Rust PdfCraft PDF inspection, text extraction, page rendering, merge/split, form/annotation/redaction editing, PDF/A verification, and DOCX/MD/HTML/RTF/PPTX export via `pdfcraft_tool`.
---

# PdfCraft PDF Skill

Use `pdfcraft_tool` (MCP tool provided by `octos-office`) for every PDF inspection, extraction, visual rendering, manipulation, redaction, form filling, comparison, or conversion task. Never shell out to Python (`pypdf`/`pdfplumber`), `pdftoppm`, or Ghostscript when `pdfcraft_tool` is available.

## Core Workflow

1. **Inspect & extract**:
   - `{ "action": "inspect", "path": "report.pdf" }` → page count, metadata, bookmarks, fonts, form fields, annotations, security, and word count.
   - `{ "action": "extract_text", "path": "report.pdf", "pages": [1, 2] }` → reading-order text (or `format: "html"`).
2. **Visual inspection**:
   - `{ "action": "render", "path": "report.pdf", "gallery": "out/pdf-preview.jpg" }` renders pages and returns an inline contact-sheet image directly to the model.
3. **Merge, split, convert, and edit**:
   - `{ "action": "combine", "inputs": ["a.pdf", "b.pdf"], "output": "merged.pdf" }`
   - `{ "action": "split", "path": "merged.pdf", "output_dir": "parts", "every": 5 }`
   - `{ "action": "export", "path": "report.pdf", "output": "report.docx" }` (supports `.docx`, `.md`, `.html`, `.rtf`, `.pptx`).
   - `{ "action": "run", "open": "report.pdf", "steps": [{ "tool": "page_rotate", "args": { "pages": [2], "degrees": 90 } }], "save": "rotated.pdf" }` — discover all 100+ tools via `tools` and `describe`.
