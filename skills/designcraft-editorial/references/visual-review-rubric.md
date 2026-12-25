# Visual Review Rubric for Print Editorial Broadsheets

Never declare a broadsheet complete solely because `designcraft-cli` exited `0` or preflight passed. Inspect **every rendered page PNG** (`page-001.png` .. `page-NNN.png`) and the multi-page gallery contact sheet against these 8 mandatory gates:

1. **Zero Overset & Zero Clipped Type:**
   - Every headline, deck, caption, story, sidebar, table cell, and footer finishes cleanly with breathing room before the frame boundary.
2. **Zero Empty Boxes or Dead Voids:**
   - No empty decorative boxes, no half-empty sidebars, and no awkward 100+ pt vertical blank bands between tables/boxes unless intentionally balanced editorial whitespace.
   - Each page should read cleanly from top running head (`y ≈ 22–46`) down to the bottom baseline (`y ≈ 1396`) above the footer (`y = 1408`).
3. **Balanced Multi-Column Flow:**
   - 4-column main stories and 2-column companion pieces use `balanceColumns: true` and `columnRule: true`; no lonely 1-line orphan final column and no uncomfortably short final column.
4. **Clean CJK Typography:**
   - Zero tofu/missing-glyph boxes; zero stretched character rivers; zero single-character orphan breaks before Latin tokens; crisp hierarchy from masthead → banner/page head → deck → subheads → body → captions → footers.
5. **Pull Quotes & Text Wrap:**
   - Floating pull quotes sit centered cleanly across 2 interior columns with generous wrap margins (`[8, 12, 8, 12]`) and zero 1-character slivers trapped on either side.
6. **Illustration Integration & Purity:**
   - Every artwork sits borderless on white newsprint at its native aspect ratio (zero distortion, zero corner stroke dots), contains **zero garbled text/letters/numbers**, and visually explains the page's core thesis with copperplate/pen-and-ink discipline.
7. **NYT Table Restraint:**
   - Horizontal rules only (zero vertical gridlines), subtle header tint (`NYT_Tint`), alternating light tint (`NYT_TintLight`), comfortable cell padding, bold accent first column, zero cramped text collisions.
8. **Cross-Page Publication Cohesion:**
   - Masthead (`A1`) + consistent running heads (`A2`–`A6`) + consistent footer attribution + unified CMYK palette (`NYT_Ink`, `NYT_Blue`, `NYT_Red`, `NYT_Ochre`) + clear evidence-grade transparency across all pages.
