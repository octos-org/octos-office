# CJK & Print Production Rules for DesignCraft

## 1. Zero Tofu Boxes (Missing Glyphs)
- Immediately after `file.new`, always run `style.paragraph.edit` on `"[Basic Paragraph]"` to set `fontFamily: "Source Han Serif SC"`, `fontStyle: "Regular"`.
- Never leave default `Source Serif 4` active in a CJK document; table cells and unstyled frames inherit `[Basic Paragraph]`.
- Verified exact macOS fonts:
  - **Inside macOS Seatbelt sandboxes** (`~/Library/Fonts` blocked, `/System/Library/Fonts` available — always verify with a 1-second `font.list` probe!):
    - `Songti SC` — `Regular`, `Bold`, `Black` (headlines, decks, body copy, drop caps, pull quotes, big stats)
    - `PingFang SC` — `Regular`, `Semibold` (kickers, section headers, subheads, captions, tables, bullets, datelines, footers)
    - `Georgia` — `Bold` (Latin masthead subtitle, page codes `A1`–`A6`)
  - **Outside user-font restrictions** (when `~/Library/Fonts` is readable):
    - `Source Han Serif SC` — `Regular`, `Bold`
    - `Source Han Sans SC` — `Regular`, `Bold`
    - `Georgia` — `Bold`

## 2. UTF-8 Byte Offsets (Critical for Multi-Style Stories)
- DesignCraft measures `text.select` `anchor` and `focus` in **UTF-8 bytes**, not Unicode code points.
- Compute offsets in Python via:
  ```python
  def utf8_len(s: str) -> int:
      return len(s.encode("utf-8"))
  ```
- When joining paragraphs with `"\n"`, increment `offset += utf8_len(para) + 1`.

## 3. Preventing CJK Justification Rivers, Single-Char Orphans & Weak Drop Caps
- For 3-line CJK drop caps (`dropCapLines: 3`), always start the lead paragraph with a visually substantial character (`华`, `这`, `整`, `硅`, `北`, `阿`) — NEVER start with single-stroke `一`, which looks tiny/broken when scaled across 3 lines.
- In narrow 6-column broadsheet measures (`~123 pt`, ~13 Chinese chars per line), mixed CJK + ASCII tokens (`Sec.2(f)`, `3B001/3B002`, `4.96%`, `ASML`, `2026-12-23`) break poorly under hard `leftJustified` when `wordSpaceMax`/`letterSpaceMax` are tight — producing ugly stretched gaps (`如  果  说`) and single-character first-line breaks (`法\n案 Sec.2(f)`).
- **Proven Fix:**
  1. Use `"align": "left"` with `"opticalMargin": true` on CJK body/lead styles (`NYT_Body`, `NYT_Lead`, `NYT_BodyNoIndent`, `NYT_Bullet`). Uniform CJK em-squares naturally align ~96% flush right without artificial rivers.
  2. Insert zero-width break opportunities `\u200b` after slashes and dashes before composing text:
     ```python
     s = re.sub(r"([/–—→])", "\\1\u200b", s)  # NOTE: "\\1\u200b", NOT raw r"\1\u200b"!
     ```

## 4. CMYK Print Swatches (`preflight.warnings == 0`)
- Never pass hex/RGB colors to `swatch.create` in `intent: "print"` documents.
- Always specify `{"c": ..., "m": ..., "y": ..., "k": ...}` with values in `0..100`.
- Keep black text at rich newsprint ink (`{"c": 0, "m": 0, "y": 0, "k": 94}`) rather than 400% rich black so fine 7–9 pt CJK strokes print razor-sharp.

## 5. Artwork Framing Without Edge Artifacts
- Set `object.stroke` to `"[None]"` (`weight: 0`) on all `content: "graphic"` frames.
- Compute frame height directly from the image's exact aspect ratio (16:9 → `round((x1 - x0) * 9.0 / 16.0, 2)`) and call `object.fit {"mode": "fillProportionally"}`.
- Check every placed image's effective PPI with `preflight.run {"minPpi": 100}` (1600–1760 px wide images placed across 4 columns = 529 pt give ~218–240 PPI, well above print minimums).
