# octos-office

Standalone **CLI + MCP Server** (stdio + HTTP) for reading, generating, unpacking, and repacking **DOCX**, **XLSX**, and **PPTX** files for [Octos](https://github.com/octos-org/octos).

- **Pure Rust OOXML**: zero LibreOffice/Python/Node runtime required for document generation or text extraction.
- **No bundled font blobs**: discovers system fonts at runtime (`OCTOS_OFFICE_FONT_DIR` or standard OS font paths).
- **Dual interface**: run as an MCP server (stdio or HTTP `POST /mcp`) or directly as a CLI.

## Install & Attach to Octos

```bash
cargo install --git https://github.com/octos-org/octos-office
octos mcp add office -- octos-office mcp
```

## HTTP MCP Mode

```bash
octos-office mcp --http 127.0.0.1:8094
```

## CLI Usage

```bash
# Extract text from DOCX, XLSX, or PPTX
octos-office extract report.docx

# Generate a DOCX/XLSX/PPTX from a JSON spec ({ "kind": "docx" | "xlsx" | "pptx", ... })
octos-office create spec.json

# Unpack and repack an OOXML package for direct XML edits
octos-office unpack deck.pptx ./deck-unpacked
octos-office pack ./deck-unpacked deck-edited.pptx

# List discovered system fonts (for PPTX/LibreOffice rendering)
octos-office fonts
```

## MCP Tools

| Tool | Description |
|---|---|
| `office_create_docx` | Generate `.docx` (title, paragraphs, tables, images) |
| `office_create_xlsx` | Generate `.xlsx` (sheets, typed values, formulas, styles) |
| `office_create_pptx` | Generate 16:9 `.pptx` (titles, bullets, images) |
| `office_extract` | Extract text from `.docx`, `.xlsx`, or `.pptx` |
| `office_unpack` | Safely unpack an OOXML archive to a directory |
| `office_pack` | Pack a directory back into an OOXML archive |
