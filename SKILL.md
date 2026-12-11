---
name: office
description: Standalone Office & PPTX CLI and MCP server for creating, extracting, unpacking, and repacking DOCX, XLSX, and PPTX documents.
---

# Office & PPTX Skill (`octos-office`)

Attach this MCP server (or invoke the `octos-office` CLI) when an agent needs to read, create, or edit `.docx`, `.xlsx`, or `.pptx` documents.

## Tools

- `office_create_docx` — Create a `.docx` document with title, paragraphs, tables, and optional embedded images.
- `office_create_xlsx` — Create an `.xlsx` workbook with multiple sheets, typed cells, formulas, bold text, fill colors, and number formats.
- `office_create_pptx` — Create a 16:9 `.pptx` presentation with editable titles, bullets, and optional PNG/JPEG images.
- `office_extract` — Extract readable text from an existing `.docx`, `.xlsx`, or `.pptx` file.
- `office_unpack` — Unpack an OOXML archive (`.docx`/`.xlsx`/`.pptx`) into a directory with zip-bomb and path-traversal protection.
- `office_pack` — Repack an unpacked OOXML directory into a valid `.docx`/`.xlsx`/`.pptx` file.

## Fonts

No bundled font blobs are embedded in the binary. Fonts are discovered at runtime from `OCTOS_OFFICE_FONT_DIR` and standard OS font directories (`/usr/share/fonts`, `/Library/Fonts`, `C:\Windows\Fonts`).
