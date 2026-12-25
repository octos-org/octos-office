# NYT Broadsheet Grid, Swatches & Typography Spec (864 × 1440 pt)

## 1. Page & 6-Column Grid Geometry

- **Page size:** `864.0 × 1440.0 pt` (`12.0" × 20.0"` classic broadsheet), `facingPages: false`, `intent: "print"`.
- **Margins:** `32.0 pt` on all four sides (`xL = 32.0`, `xR = 832.0`, printable width `800.0 pt`).
- **Columns:** `6` columns, `gutter = 12.0 pt` → each column width `COL_W = (800 - 5 * 12) / 6 = 123.3333 pt`.
- **Helper formula:**
  ```python
  def col_x(c1, c2):
      x0 = 32.0 + (c1 - 1) * (123.3333 + 12.0)
      x1 = 32.0 + c2 * 123.3333 + (c2 - 1) * 12.0
      return round(x0, 2), round(x1, 2)
  ```
  - 1 col: `123.33 pt` | 2 cols: `258.67 pt` | 4 cols: `529.33 pt` | 6 cols: `800.00 pt`.
  - Exact 16:9 centerpiece artwork across 4 cols (`529.33 pt` wide): `img_h = round(529.33 * 9 / 16, 2) = 297.75 pt` (+ `33 pt` caption = `331 pt` total block height).
- **Vertical rhythm:**
  - `A1` Masthead + Ears + Dateline: `y = 24..115`; Banner + Deck + Byline: `y = 122..240`; Above-the-fold Hero + KPI + Col 6: `y = 248..614`; Main 4-Col Story + Right Tables/Boxes: `y = 630..1396`; Footer: `y = 1408..1428`.
  - `A2`–`A6` Running Head (`thickThin` rule at `y = 45.5`): `y = 22..46`; Kicker + PageHead + Deck: `y = 54..140`; Hero (Cols 1–4) + KPI/Table Rail (Cols 5–6): `y = 148..479`; Balanced 4-Col Story (Cols 1–4): `y = 488..980` (with floating pull quote around `y = 715..815`); Lower Broadsheet Data Tables / Synthesis Strip: `y = 990..1396`; Footer: `y = 1408..1428`.

## 2. CMYK Print Swatches

| Name | CMYK (`0..100`) | Role |
|---|---|---|
| `NYT_Ink` | `0, 0, 0, 94` | Primary carbon black ink (headlines, body, thick rules) |
| `NYT_Slate` | `0, 0, 0, 70` | Decks, captions, bylines, running heads |
| `NYT_Muted` | `0, 0, 0, 48` | Credits, attributions, source footers |
| `NYT_Rule` | `0, 0, 0, 24` | Hairline dividers (`0.45–0.6 pt`), column rules, table inner horizontal rules |
| `NYT_Tint` | `2, 2, 4, 5` | Warm newsprint callout box fill & table headers |
| `NYT_TintLight` | `1, 1, 2, 2` | Alternating table row zebra fill |
| `NYT_TintBlue` | `8, 3, 0, 2` | Front-page index strip tint |
| `NYT_Blue` | `70, 35, 8, 14` | Institutional/analytical accent (subheads, table headers, blue pull quotes) |
| `NYT_Red` | `12, 92, 90, 14` | Urgent editorial accent (alert kickers, big stats, redline tables) |
| `NYT_Ochre` | `12, 48, 86, 12` | Archival timeline / regulatory baseline accent |

## 3. Verified Typographic Hierarchy (CJK + Latin)

| Style | Font | Size / Leading (pt) | Color & Notes |
|---|---|---|---|
| `NYT_Masthead` | Source Han Serif SC Bold | `42 / 46` | `NYT_Ink`, center, `tracking: 40` |
| `NYT_MastSub` | Georgia Bold | `9.2 / 12` | `NYT_Slate`, center, `tracking: 120` |
| `NYT_Banner` (A1) | Source Han Serif SC Bold | `34 / 40` | `NYT_Ink`, left |
| `NYT_PageHead` (A2–A6) | Source Han Serif SC Bold | `26.5 / 31` | `NYT_Ink`, left |
| `NYT_SecHead` | Source Han Serif SC Bold | `17 / 21` | `NYT_Ink`, left |
| `NYT_SmallHead` | Source Han Serif SC Bold | `12.6 / 16` | `NYT_Ink`, left |
| `NYT_Deck` | Source Han Serif SC Regular | `10.8 / 15` | `NYT_Slate`, left (allow 2 lines: 30 pt box) |
| `NYT_Lead` | Source Han Serif SC Regular | `9.0 / 13.5` | `dropCapLines: 3, dropCapChars: 1`, `align: "left"`, `opticalMargin: true` |
| `NYT_Body` | Source Han Serif SC Regular | `9.0 / 13.5` | `firstLineIndent: 18`, `align: "left"`, `opticalMargin: true` |
| `NYT_BodyNoIndent` | Source Han Serif SC Regular | `8.6 / 12.8` | Narrow sidebars & fact-check copy |
| `NYT_Subhead` | Source Han Sans SC Bold | `9.0 / 12.2` | `NYT_Blue`, `spaceBefore: 6`, `spaceAfter: 2` |
| `NYT_PullQuote` | Source Han Serif SC Bold | `12.2 / 16.8` | Top `2.0 pt` accent rule, bottom `0.75 pt` ink rule |
| `NYT_BigStat` | Source Han Serif SC Bold | `16.2 / 18.8` | `NYT_Red` / `NYT_Blue` / `NYT_Ink` KPI values |
| `NYT_TableTitle` | Source Han Serif SC Bold | `11.8 / 15.0` | Concise 1-line title (`19 pt` box) |
| `NYT_Table` cells | Source Han Sans SC Regular/Bold | `7.4–8.0 / +2.6` | Col 0 bold accent; horizontal rules only |
| `NYT_Caption` | Source Han Sans SC Regular | `7.5 / 10.6` | `NYT_Slate`, credit tail in `NYT_Muted` `7.0 pt` |
| `NYT_Footer` | Source Han Sans SC Regular | `7.2 / 10.0` | `NYT_Muted` beneath `0.75 pt` ink rule at `y = 1408` |
