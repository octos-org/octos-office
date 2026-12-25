# DesignCraft `.dcs` Command & CLI Reference (v0.23.0 Verified)

Every non-empty line in a `.dcs` file is `<command_id> <json_params>` indexed from `0`.
Reference earlier command outputs with `"$<line_index>.id"` or `"$<line_index>.story"`.
Do not add blank lines or comments if computing line indices programmatically — or track exact emitted command index `idx = len(lines)`.

## 1. CLI Invocations

```bash
# Compile .dcs -> native .designcraft + print PDF + InDesign IDML
designcraft-cli script work/issue.dcs \
  --save output/issue.designcraft \
  --export output/issue.pdf \
  --export output/issue.idml \
  > work/run_result.json

# Render all pages to PNG (output/pages/page-001.png .. page-NNN.png)
# NOTE: --all-pages is ONLY on `run --in`, NEVER on `script`!
designcraft-cli run \
  --in output/issue.designcraft \
  --scale 1.6 \
  --all-pages output/pages

# Discover commands & exact parameter schema
designcraft-cli commands <filter>
designcraft-cli describe <command_id>

# Validate exported PDF
designcraft-cli validate-pdf output/issue.pdf
```

## 2. Document, Swatches & Styles

```json
// Create 6-page 12"x20" print broadsheet (coordinates in points, y downward)
file.new {"width": 864.0, "height": 1440.0, "pages": 6, "facingPages": false, "intent": "print", "units": "points", "margins": {"top": 32, "bottom": 32, "inside": 32, "outside": 32}, "columns": 6, "gutter": 12.0, "title": "Edition Title"}

// MANDATORY FIRST STYLE EDIT for CJK: replace Latin default [Basic Paragraph]
style.paragraph.edit {"name": "[Basic Paragraph]", "para": {"align": "left", "firstLineIndent": 0, "spaceBefore": 0, "spaceAfter": 0}, "chars": {"fontFamily": "Source Han Serif SC", "fontStyle": "Regular", "size": 9.0, "leading": {"kind": "points", "value": 13.2}}}

// Create CMYK print swatch (values 0..100; avoids RGB preflight warnings)
swatch.create {"name": "NYT_Ink", "color": {"c": 0, "m": 0, "y": 0, "k": 94}}

// Create paragraph style (supports dropCapLines, dropCapChars, opticalMargin, tracking, leading)
style.paragraph.create {"name": "NYT_Lead", "para": {"align": "left", "opticalMargin": true, "firstLineIndent": 0.0, "spaceAfter": 2.4, "dropCapLines": 3, "dropCapChars": 1}, "chars": {"fontFamily": "Source Han Serif SC", "fontStyle": "Regular", "size": 9.0, "leading": {"kind": "points", "value": 13.5}, "fill": "NYT_Ink"}}
```

## 3. Rules, Shapes & Text Frames

Spread index `spread` is 0-based (`0` = Page 1 / A1, `5` = Page 6 / A6 when `facingPages: false`).
`rect` is `[x0, y0, x1, y1]` in points.

```json
// Horizontal hairline or classic thickThin masthead rule
line.create {"spread": 0, "a": [32.0, 93.0], "b": [832.0, 93.0]}
object.stroke {"ids": ["$10.id"], "swatch": "NYT_Ink", "weight": 2.8, "type": {"kind": "thickThin"}}

// Background tint panel
frame.create {"spread": 0, "rect": [32.0, 248.0, 155.33, 614.0], "content": "unassigned"}
object.fill {"ids": ["$12.id"], "swatch": "NYT_Tint"}
object.stroke {"ids": ["$12.id"], "swatch": "NYT_Rule", "weight": 0.5}

// Multi-column balanced newspaper story with hairline column rules
frame.create {"spread": 0, "rect": [32.0, 630.0, 561.33, 1396.0], "content": "text", "text": "Para 1\nPara 2"}
object.stroke {"ids": ["$15.id"], "swatch": "[None]", "weight": 0}
object.textFrameOptions {"ids": ["$15.id"], "columns": 4, "gutter": 12.0, "balanceColumns": true, "columnRule": true, "columnRuleWeight": 0.45, "columnRuleColor": "NYT_Rule"}

// Apply paragraph/character styles using UTF-8 BYTE offsets!
text.select {"story": "$15.story", "anchor": 0, "focus": 42}
style.paragraph.apply {"name": "NYT_Lead", "clearOverrides": true}
type.char {"attrs": {"fill": "NYT_Red", "size": 8.0}}
```

## 4. Floating Pull Quote with Text Wrap

Create the pull-quote frame **after** the underlying multi-column article frame so it sits above and pushes story lines around it:

```json
frame.create {"spread": 0, "rect": [181.33, 956.0, 412.0, 1074.0], "content": "text", "text": "「Quote text」\n—— Attribution"}
object.fill {"ids": ["$20.id"], "swatch": "[Paper]"}
object.stroke {"ids": ["$20.id"], "swatch": "[None]", "weight": 0}
object.textFrameOptions {"ids": ["$20.id"], "inset": [7, 10, 6, 10], "verticalJustification": "center"}
object.textWrap {"ids": ["$20.id"], "mode": "boundingBox", "offset": [8, 12, 8, 12]}
```

## 5. Placing Borderless Editorial Artwork

```json
frame.create {"spread": 0, "rect": [167.33, 248.0, 696.67, 545.75], "content": "graphic"}
object.fill {"ids": ["$30.id"], "swatch": "[Paper]"}
object.stroke {"ids": ["$30.id"], "swatch": "[None]", "weight": 0}
file.place {"path": "/abs/path/to/assets/a1-hero.png", "frame": "$30.id", "embed": true}
object.fit {"ids": ["$30.id"], "mode": "fillProportionally"}
```

## 6. Native Horizontal-Rule-Only NYT Data Tables

```json
frame.create {"spread": 0, "rect": [573.33, 908.5, 832.0, 1185.0], "content": "text", "text": ""}
object.stroke {"ids": ["$40.id"], "swatch": "[None]", "weight": 0}
text.select {"story": "$40.story", "anchor": 0, "focus": 0}
table.insert {"rows": 5, "cols": 3, "headerRows": 1, "width": 258.67}

// Strip all vertical borders; add light inner horizontal hairlines
table.setCell {"story": "$40.story", "rows": [0, 5], "cols": [0, 2], "insets": [3.5, 4.0, 3.5, 4.0], "vj": "center", "stroke": {"edges": ["left", "right", "innerVertical"], "weight": 0, "color": "[None]"}}
table.setCell {"story": "$40.story", "rows": [0, 5], "cols": [0, 2], "stroke": {"edges": ["innerHorizontal"], "weight": 0.45, "color": "NYT_Rule"}}
table.setCell {"story": "$40.story", "row": 0, "cols": [0, 2], "fill": "NYT_Tint", "stroke": {"edges": ["top", "bottom"], "weight": 1.0, "color": "NYT_Ink"}}
table.setCell {"story": "$40.story", "row": 5, "cols": [0, 2], "stroke": {"edges": ["bottom"], "weight": 1.0, "color": "NYT_Ink"}}

// Column widths (CRITICAL: sum MUST equal exact frame width round(x1 - x0, 2)!
// Never allow sum(col_widths) > frame width or right-edge columns will overflow off the page!)
table.setColumnWidth {"story": "$40.story", "col": 0, "width": 48.0}
table.setColumnWidth {"story": "$40.story", "col": 1, "width": 192.0}
table.setColumnWidth {"story": "$40.story", "col": 2, "width": 18.67}

// Populate cells (row 0 = header, rows 1..N = body)
table.setCell {"story": "$40.story", "row": 0, "col": 0, "text": "节点"}
table.setCell {"story": "$40.story", "row": 1, "col": 0, "text": "D 日", "fill": "NYT_TintLight"}

// Style header & body cells
table.select {"story": "$40.story", "row": 0, "cols": [0, 2], "what": "cell"}
type.char {"attrs": {"fontFamily": "Source Han Sans SC", "fontStyle": "Bold", "size": 7.6, "leading": {"kind": "points", "value": 10.2}, "fill": "NYT_Ink"}}
type.para {"attrs": {"align": "left", "firstLineIndent": 0, "spaceBefore": 0, "spaceAfter": 0}}
table.select {"story": "$40.story", "rows": [1, 5], "cols": [0, 2], "what": "cell"}
type.char {"attrs": {"fontFamily": "Source Han Sans SC", "fontStyle": "Regular", "size": 7.4, "leading": {"kind": "points", "value": 10.0}, "fill": "NYT_Ink"}}
type.para {"attrs": {"align": "left", "firstLineIndent": 0, "spaceBefore": 0, "spaceAfter": 0}}
```

## 7. Built-in Machine Audit Commands (Append at End of `.dcs`)

```json
story.get {"story": "$15.story"}
preflight.run {"minPpi": 100}
font.list {}
```

Parse `work/run_result.json`:
- `res["completed"] == total_commands` and `res.get("failedIndex") is None`
- For every `story.get` result: `item.get("overset") is None`
- For `preflight.run`: `pf["errors"] == 0 and pf["warnings"] == 0`
- For `font.list`: every item has `missing == False`, `styleMissing == False`, `matchStatus == "exact"`.
