# Petard Obsidian-Silk Islands Design Guideline

Reference for `petard-ui` surfaces, modals, and reusable form/filter primitives. Keep every native view aligned with this system so Settings, Memory, Facts, Entry, Agents, Review, and future surfaces feel like one coherent instrument rather than mixed egui chrome.

## 1. Surface & Color Tokens

| Role | Token / Constant | Hex | Usage |
| --- | --- | --- | --- |
| Obsidian-silk shell | `shell::SHELL_BG` | `#131419` | Window shell backdrop, modal shell container, navigation rail background (transparent over shell), dropdown menu popover surface. |
| Matte recessed island | `Tokens::bg_island` / `shell::island_frame` | `#09090C` | Primary content panes recessed inside the `#131419` shell (Settings content pane, Entry panel, Memory/Facts/Chat/Review islands). |
| Control fill (rest) | `shell::CONTROL_BG` | `#11151E` | Inputs, search boxes, segmented control tracks, dropdown triggers, off-state toggles, secondary buttons, steppers, slider tracks, keycap chips. |
| Control hover | `shell::CONTROL_HOVER_BG` | `#151A25` | Hover lift on idle controls, close buttons, rail items, dropdown rows. |
| Control active / pressed | `shell::CONTROL_ACTIVE_BG` | `#1B2130` | Active press feedback on tonal controls and secondary buttons. |
| Control disabled | `shell::CONTROL_DISABLED_BG` | `#0E1118` | Disabled tonal controls (`t.muted` text at reduced opacity). |
| Selected pill | `shell::CONTROL_SELECTED_BG` | `#231E4A` | Active segmented control option, active category rail item, selected dropdown row (borderless purple-tinted fill). |
| Primary accent | `Tokens::purple` | `#7C5CFF` | Primary action buttons, on-state toggle track, active slider fill, active rail icon, focus rings (`gamma_multiply(0.85)`). |
| Danger accent | `Tokens::danger` | `#FF5C7A` | Destructive buttons (borderless crimson tint at `0.20` alpha at rest, `0.32` hover). |

## 2. Geometry, Borders, and Focus Rings

- **Corner radius:** `shell::ISLAND_RADIUS = 8` pt on recessed content islands, modal shells, inputs, dropdown triggers, segmented tracks, steppers, buttons, and rail selection pills. Inner nested pills (active segments, dropdown option rows, keycaps) use `6` pt; small status badges (`Local`, `Host`) use `5` pt.
- **Zero borders at rest:** `Stroke::NONE` on modal chrome, content islands, rail items, segmented tracks, toggles, dropdowns, inputs, buttons, and rows. Never draw 1 px outer chrome frames or 1 px hairline dividers between setting rows or between a navigation rail and its content island.
- **Negative space over hairlines:** Separate structural panes using the `shell::SHELL_GUTTER_X` (8 pt) shell bezel/gutter and tonal contrast (`#131419` shell vs `#09090C` recessed matte island). Separate rows vertically with whitespace (`14` pt item spacing + `4` pt breathing room).
- **Focus cue:** Paint a crisp 1.0 pt inside stroke in `t.purple.gamma_multiply(0.85)` (`StrokeKind::Inside`) only when a control has keyboard focus (or a dropdown menu is open).

## 3. Reusable Islands Primitives (`crates/ui/src/widgets.rs`, re-exported from `crate::shell`)

Use these primitives for every new form, filter bar, popover, or settings surface instead of raw `egui::TextEdit`, `ui.checkbox`, `ui.selectable_label`, `egui::ComboBox`, `egui::Slider`, `egui::DragValue`, or `ui.button`:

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
