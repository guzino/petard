# Petard Obsidian-Silk Islands Design Guideline

Reference for `petard-ui` surfaces, modals, and reusable form/filter primitives. Keep every native view aligned with this system so Settings, Memory, Facts, Entry, Agents, Review, and future surfaces feel like one coherent instrument rather than mixed egui chrome.

## 1. Surface & Color Tokens

| Role | Token / Constant | Hex | Usage |
| --- | --- | --- | --- |
| Obsidian-silk shell | `shell::SHELL_BG` | `#131419` | Window shell backdrop, modal shell container, navigation rail background (transparent over shell), dropdown menu popover surface. |
| Matte recessed island | `Tokens::bg_island` / `shell::island_frame` | `#09090C` | Primary content panes recessed inside the `#131419` shell (Settings content pane, Entry panel, Memory/Facts/Chat/Review islands). |
| Control fill (rest) | `shell::CONTROL_BG` (= chat `SURFACE_2`) | `#171A25` | Buttons, dropdown triggers, steppers, segmented tracks, toolbar bars. |
| Control hover | `shell::CONTROL_HOVER_BG` (= chat `SURFACE_3`) | `#202433` | Hover lift on controls and list rows. |
| Control pressed | `shell::CONTROL_ACTIVE_BG` (= chat `BTN_HOVER`) | `#242737` | Pressed feedback. |
| Control disabled | `shell::CONTROL_DISABLED_BG` (= chat `SURFACE_1`) | `#11131B` | Disabled controls (`t.muted` text at reduced opacity). |
| Input fill | `shell::INPUT_BG` (= chat `SURFACE_1`) | `#11131B` | Single- and multi-line text inputs, search fields, checkbox boxes. |
| Control border | `shell::CONTROL_BORDER` (= chat `DOT_SEP`) / `CONTROL_BORDER_HOVER` | `#2D3247` / `#3E4560` | 1 pt border on every control at rest / on hover. |
| Selected pill | `shell::CONTROL_SELECTED_BG` (= chat `VIOLET_TINT_HI`) | `#272045` | Active segment, selected row, active dropdown row (text in `VIOLET_TEXT`). |
| Accent | `shell::ACCENT` (= chat `VIOLET`) / `ACCENT_FOCUS` | `#7C4DFF` / `#8D63FF` | Primary buttons, on-state toggles/checkboxes, slider fill, focus/open border. |
| Danger accent | `Tokens::danger` | `#FF5C7A` | Destructive buttons (crimson tint fill + tinted border). |

The Agents chat (`crate::chat::palette`) is the reference: every other surface uses the same tokens through `crate::shell`, never its own colors.

## 2. Geometry, Borders, and Focus Rings

- **Corner radius:** content islands and modal shells use `shell::ISLAND_RADIUS` (8 pt). Controls use `shell::CONTROL_RADIUS` (7 pt, chat `R_CTRL`); nested pills/rows use 6 pt; small badges 5 pt.
- **Control height:** `shell::CONTROL_HEIGHT` (27 pt), the same as the chat header tabs and composer pills.
- **Control borders:** every control carries a 1 pt `CONTROL_BORDER` at rest and `CONTROL_BORDER_HOVER` on hover; it turns `ACCENT_FOCUS` when focused or open (`shell::paint_control_border`). Primary buttons use a soft violet border; danger buttons a crimson one. Ghost and icon buttons are borderless and only show a `CONTROL_BG` wash on hover.
- **No structural hairlines:** islands, modal chrome and rail items stay borderless; separate panes with the 8 pt shell gutter and tonal contrast, rows with whitespace.

## 3. Reusable Islands Primitives (`crates/ui/src/widgets.rs`, re-exported from `crate::shell`)

Use these primitives for every form, filter bar, popover, toolbar, or settings surface instead of raw `egui::TextEdit`, `ui.checkbox`, `ui.selectable_label`, `egui::ComboBox`, `egui::Slider`, `egui::DragValue`, `egui::RadioButton`, or `ui.button`:

- **`shell::themed_text_area`** — Multi-line input (`INPUT_BG`, shared border, violet focus).
- **`shell::themed_checkbox`** — 14 pt box; violet fill + check when on.
- **`shell::themed_selectable`** — Selectable row/pill (replaces `selectable_label` and radio lists).
- **`shell::themed_ghost_button`** — Low-emphasis text action (chat "subtle" button).
- **`shell::themed_icon_button`** — Icon-only action with tooltip + accessible label (chat ghost icon button).

- **`shell::themed_search_input`** — Frameless single-line search bar with geometric magnifying glass, optional clear `X`, `#11151E` fill, and purple focus ring. Used in Facts, Entry, and filter bars.
- **`shell::themed_text_input`** (`TextInputOptions`) — General-purpose single-line text and masked password input (`.password(true)`, `.clearable(true)`, `.monospace(true)`). Used in Settings Connection URLs and Model configuration; reusable for Memory address/filter inputs and Facts editors.
- **`shell::themed_toggle`** — Borderless pill switch (`34 x 18` pt) with `#11151E` off track, `t.purple` on track, circular thumb, click + keyboard `Space`/`Enter` toggle, and standard `Response::changed()` semantics.
- **`shell::themed_segmented_control`** (`SegmentOption`) — Mutual-exclusion tonal pill group (`#11151E` track, `#231E4A` borderless active pill). Automatically falls back to optional `.short_label(...)` with full-label hover tooltip and wraps cleanly into rows at narrow widths so controls never clip or overlap.
- **`shell::themed_dropdown`** (`DropdownOption`) — Borderless `#11151E` trigger with geometric chevron (`icons::paint_chevron`) and borderless `#131419` foreground menu with `#231E4A` active row + geometric checkmark (`icons::paint_check_icon`), Escape-to-close, and automatic above/below viewport placement.
- **`shell::themed_primary_button` / `themed_secondary_button` / `themed_danger_button`** (`themed_button`, `ButtonVariant`) — Consistent `28` pt height, `ISLAND_RADIUS` corners, borderless tonal fills, disabled states, and purple focus rings.
- **`shell::themed_slider_i32`** — Stepped integer slider with `#11151E` track, `t.purple` active fill, circular thumb with hover halo, keyboard Left/Right stepping, and inline value readout.
- **`shell::themed_stepper_i32`** — Unified `#11151E` numeric stepper (`-` / value / `+`) with min/max boundary disabling and keyboard Up/Down support.

## 4. Responsive Modal Anatomy (Settings Reference)

- **Wide (`>= 640` pt modal, capped at `720` pt):** Left category rail (`172` pt) with icon + label sitting transparently on the `#131419` modal shell; right recessed `#09090C` content island inset by `8` pt on right and bottom. Setting rows render text and control side-by-side when text column width `>= 180` pt.
- **Medium (`< 640` pt modal):** Category rail collapses to a `48` pt icon-only rail with hover tooltips while keeping the recessed `#09090C` content island generous.
- **Narrow (`~360` pt modal):** Compact icon rail + stacked setting rows (control moves below label/description with full column width) and wrapping segmented controls so nothing clips outside the island.
