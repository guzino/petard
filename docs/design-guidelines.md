# Petard Design Guidelines

Status: **current baseline** (adopted after PRs #249-#253 and the chat-language alignment). Every
surface of `petard-ui` (Agents, Review and git controls, Welcome/Entry, Memory, IR Graph, Facts,
Settings, dialogs, title bar, bottom bar) follows these rules until a later decision changes them.
When this document and the code disagree, fix one of them in the same PR.

Read together with [`AGENTS.md`](../AGENTS.md) (product direction) and
[`engineering-guidelines.md`](engineering-guidelines.md) (process).

---

## 1. Principles

1. **The Agents chat is the reference.** Its palette (`crate::chat::palette`) is the single source
   of color. Other surfaces reach it through `crate::shell` tokens and the control kit, never
   through their own hex values.
2. **One control kit.** Buttons, inputs, selectors, toggles and rows come from
   `crate::widgets` (re-exported by `crate::shell`). Raw egui widgets (`ui.button`,
   `egui::Button`, `TextEdit`, `ComboBox`, `ui.checkbox`, `RadioButton`, `selectable_label`,
   `Slider`, `DragValue`) are not used for UI controls.
3. **Icons are vectors, never text.** No `>`, `v`, `<-`, `->`, `+`, `x`, `▶`, `✕` spelled in labels.
4. **Flat, dark, quiet.** Depth comes from surface steps, not shadows or chrome. Structural panes
   have no borders; only controls carry a 1 pt border.
5. **Runtime state first.** Status, progress and results are shown where the user is already
   looking, in plain language, and never as developer pseudo-API text.

---

## 2. Color tokens

### 2.1 Surfaces (darkest to lightest)

| Token | Hex | Use |
| --- | --- | --- |
| `Tokens::bg_island` / `bg_deep` | `#09090C` | Recessed content islands (Settings pane, Entry, Memory, Facts, Review). |
| `palette::WELL_BG` | `#08090D` | Agents chat island canvas. |
| `palette::INSET_BG` | `#0B0D13` | Nested wells: code/diff blocks, composer input well, tab track, file-viewer body. |
| `shell::SHELL_BG` | `#131419` | Window shell, gutters, modal shell, menu popovers. |
| `palette::SURFACE_1` = `shell::INPUT_BG` | `#11131B` | Text inputs, cards, tool groups, thought rows, composer dock, disabled controls. |
| `palette::SURFACE_2` = `shell::CONTROL_BG` | `#171A25` | Controls at rest, elevated pills, hover wash on rows and ghost buttons. |
| `palette::SURFACE_3` = `shell::CONTROL_HOVER_BG` | `#202433` | Control hover. |
| `palette::BTN_HOVER` = `shell::CONTROL_ACTIVE_BG` | `#242737` | Control pressed. |
| `palette::VIOLET_TINT_HI` = `shell::CONTROL_SELECTED_BG` | `#272045` | Selected row, active segment, active dropdown row. |

### 2.2 Text

| Token | Hex | Use |
| --- | --- | --- |
| `TEXT_HEADING` | `#F0F2F8` | Titles, active tab, hovered control text. |
| `TEXT_PRIMARY` | `#D9DDE8` | Body text, control labels at rest. |
| `TEXT_SECONDARY` | `#98A0B5` | Secondary labels, ghost buttons, inactive tabs. |
| `TEXT_MUTED` | `#5C637A` | Meta text (durations, counts, word counts), placeholders, icons at rest. |
| `CODE_TEXT` | `#CBD5E1` | Monospace code, paths, addresses. |

### 2.3 Accent and semantic colors

| Role | Token | Hex | Use |
| --- | --- | --- | --- |
| Accent | `shell::ACCENT` (= `VIOLET`) | `#7C4DFF` | Primary buttons, on-state toggles/checkboxes, slider fill, selection bar. |
| Accent hover / focus | `ACCENT_HOVER` / `ACCENT_FOCUS` | `#8D63FF` | Primary hover; 1 pt focus/open border on controls. |
| Accent text | `VIOLET_TEXT` | `#C4A5FF` | Text on selected rows/segments, "locked" labels. |
| Danger | `Tokens::danger` / `ROSE_TEXT` | `#FF5C7A` / `#FB7185` | Destructive buttons, errors. |
| File / link | `TEAL_TEXT` | `#5EEAD4` | Workspace file tags, file activity. |
| Code / diff | `DIFF_ADD_*`, `DIFF_DEL_*` | | Diff lines only. |

### 2.4 Status colors (calm, no glow)

| State | Hex | Glyph |
| --- | --- | --- |
| Ready / done | `#4FC286` (green) | Solid dot / check |
| Running | `#E3B341` (yellow) | Rotating arc |
| Idle | `#7A8197` (gray) | Hollow ring |
| Error | `#E56B7D` (muted rose) | Solid dot |

Status is never shown with neon halos, glows or underglow bars. Inactive items draw the same
color slightly dimmed (alpha ~170).

---

## 3. Geometry

| Token | Value | Use |
| --- | --- | --- |
| `shell::CONTROL_HEIGHT` | 27 pt | Every single-line control: buttons, inputs, dropdowns, steppers, segmented tracks, chat header tabs, composer pills. |
| `shell::CONTROL_RADIUS` (= `R_CTRL`) | 7 pt | Controls. Nested segments/rows inside a control use `CONTROL_RADIUS - 1`. |
| `shell::ISLAND_RADIUS` (= `R_ISLAND`) | 8 pt | Content islands (the Agents chat island too), modal shells. |
| `shell::ISLAND_HEADER_INSET_X` / `_TOP` | 8 / 4 pt | A header row at the top of an island (chat header, side dock header). |
| `palette::R_CARD` | 10 pt | Cards, tool-call and thought rows. |
| `palette::R_CHIP` | 5 pt | Small badges and chips. |
| Summary row height | 33 pt (`timeline::SUMMARY_ROW_H`) | Collapsible thought rows and the tool-call group share one height, radius and 12 pt padding. |
| Icon-only button | 24 x 22 pt | `themed_icon_button`, chat `ghost_icon_button`. |
| Gutters | 8 pt (`SHELL_GUTTER_X`) | Space between islands; no divider lines. |

---

## 4. Control language

All controls follow the same states (`shell::paint_control_border` draws the border):

| State | Fill | Border (1 pt) | Text |
| --- | --- | --- | --- |
| Rest | `CONTROL_BG` (inputs: `INPUT_BG`) | `CONTROL_BORDER` `#2D3247` | `TEXT_PRIMARY` |
| Hover | `CONTROL_HOVER_BG` (inputs keep fill) | `CONTROL_BORDER_HOVER` `#3E4560` | `TEXT_HEADING` |
| Pressed | `CONTROL_ACTIVE_BG` | hover border | `TEXT_HEADING` |
| Focused / open | unchanged | `ACCENT_FOCUS` | unchanged |
| Disabled | `CONTROL_DISABLED_BG` | rest border | `TEXT_MUTED` at reduced opacity |

### 4.1 Emphasis

- **Primary** (`themed_primary_button`): solid `ACCENT`, soft violet border. **At most one per
  form, dialog step, or action group** (Approve, Export, Create, Clone, Save, Go).
- **Secondary** (`themed_secondary_button`): everything else that is a real action.
- **Danger** (`themed_danger_button`): destructive or irreversible (Reject, Delete, Kill target,
  Overwrite on disk, Exit anyway). Confirmation dialogs pair one danger with a secondary Cancel.
- **Ghost** (`themed_ghost_button`): low-emphasis text actions (Back, Refresh, Load more,
  Remove from list). Transparent at rest, `CONTROL_BG` wash on hover.
- **Icon-only** (`themed_icon_button`, chat `ghost_icon_button`): row actions (close, copy,
  pin, reply, reuse). Must have a tooltip and an accessible label (`widget_info`).
- Choices that should not push the user (for example SSH "Trust and continue" vs "Do not trust")
  use **equal emphasis**.

### 4.2 Control kit (`crate::shell` re-exports `crate::widgets`)

| Need | Primitive |
| --- | --- |
| Button | `themed_button(variant)`, `themed_primary_button`, `themed_secondary_button`, `themed_danger_button` |
| Button with leading icon | `themed_button_with_icon(Some(KitIcon::Plus), "New", variant, enabled)` |
| Low-emphasis action | `themed_ghost_button`, `themed_ghost_button_with_icon(Some(KitIcon::Back), "Back to Index")` |
| Expand / collapse | `themed_disclosure(label, open)` |
| Icon-only action | `themed_icon_button(tooltip, enabled, paint_icon)` |
| Single-line input | `themed_text_input(TextInputOptions)` (`.password`, `.monospace`, `.clearable`) |
| Multi-line input | `themed_text_area(rows, monospace)` |
| Search | `themed_search_input` |
| Pick one of many | `themed_dropdown(DropdownOption)` |
| Pick one of 2-5 | `themed_segmented_control(SegmentOption)` |
| Row of tabs | `themed_tab_strip` (tabs laid out in a `Ui`), `TabStripScroll` (tabs placed by hand), `themed_tab` (a compact tab with a status dot or close icon) |
| Selectable row / pill / radio list | `themed_selectable(selected, label, full_width)` |
| On/off setting | `themed_toggle` |
| Checkbox | `themed_checkbox` |
| Numbers | `themed_stepper_i32`, `themed_slider_i32` |
| Right-click menu | `themed_context_menu(resp, ..)` with `themed_menu_item(MenuItem)` rows and `themed_menu_separator` |

If a surface needs something the kit lacks, **add it to the kit** (with a test), then use it.
Local one-off controls are allowed only with a comment explaining why, painted with the shell
tokens and `paint_control_border`.

#### Context menus

Every right-click menu is built from the kit, never `ui.button` or `egui::Button`:

```rust
shell::themed_context_menu(&resp, |ui| {
    if shell::themed_menu_item(ui, t, MenuItem::new("Copy").shortcut("Ctrl+C")) {
        // act; the helper already closed the menu
    }
    shell::themed_menu_separator(ui);
    let remove = MenuItem::new("Remove from list").icon(KitIcon::Trash);
    if shell::themed_menu_item(ui, t, remove.enabled(can_remove)) { /* ... */ }
});
```

For a region whose children keep their own clicks (a chat bubble with selectable text and
links), use `shell::themed_region_menu(ui, id, rect, |ui| -> bool)` instead: it adds no click
sense over the region, so selection and links inside still work. Return `true` from the closure
once an item ran, to close the menu.

- A menu is as wide as its widest row (icon, label, shortcut and padding), at least
  `MENU_MIN_W` (160 pt) and at most `MENU_MAX_W` (360 pt), never the width of the panel it
  opens over. Longer labels end in `…` with the full text on hover. Rows and separators span
  the menu, and the menu stays inside the window.
- Labels are sentence-case verbs ("Copy path", "Show in Console") with no trailing shortcut
  text: shortcuts go in `.shortcut("Ctrl+C")`, drawn right-aligned and muted.
- Actions that cannot run right now stay in the menu, disabled (`.enabled(false)`), so the
  menu does not change shape; hide a row only when it never applies to that target.
- Group with `themed_menu_separator`: navigation and copy first, state changes next,
  destructive actions (vector `KitIcon::Trash`) last.
- A clicked item closes the menu; callers only act on the returned `bool`.

Known kit gaps to close next: menu button, dropdown with sections/scroll, fixed-height
scrolling text area, `enabled` on selectable/checkbox/segmented, a warning/success style for
selectables, explicit ids on text inputs.

---

## 5. Icons

- Use vector icons: `shell::KitIcon` / `paint_kit_icon` (plus, back, chevrons),
  `crate::icons` (folder, check, chevron, plus, copy, git branch, gear, panel toggles, nav),
  and `chat::palette::GlyphIcon` (reply, copy, reuse, check, close, triangles, bolt, ...).
- The material icon font (`egui_material_icons`) is acceptable where it is already used (IR
  graph cards and zoom bar), since it renders real icons.
- **Never** spell an icon with text. `widgets::tests::ui_labels_never_use_text_glyphs_as_icons`
  fails the build on labels like `"> Details"`, `"v Details"`, `"<- Back"`, `"+ New"` or an
  `"v"`/`">"` arrow pair. Data notation (for example `0x401000 <- 2a` in a write log) is not
  an icon and is fine.
- New icons are drawn at about 10 x 10 pt, 1.3-1.6 pt strokes, in the control's text color.

---

## 6. Typography

| Use | Font |
| --- | --- |
| Control labels | proportional 12.5 pt |
| Ghost buttons, meta rows, activity line | proportional 11.5-12 pt |
| Section labels | proportional 10.5-11 pt, `TEXT_MUTED` |
| Code, paths, addresses, file viewer | monospace 11.5-12 pt, `CODE_TEXT` |
| Durations, counts in rows | monospace 10.8 pt, `TEXT_MUTED` |

Text truncates with ASCII `...` (tail) and the full value goes in the tooltip. Where egui's own
elision does the cut (`TextWrapping::overflow_character`, a single `char`, e.g. multi-row wrapped
text), the `…` glyph is allowed instead. Copy is plain English: "Opened ir.rs:12", not
`petard.open_file("...")`.

---

## 7. Layout patterns

- **Shell:** `SHELL_BG` window with recessed islands separated by 8 pt gutters. Islands and
  modal chrome are borderless; no hairline dividers between panes or rows.
- **Title bar (left):** menu, sidebar toggle, then project name (folder icon, click
  copies the workspace path) and repository indicator (git-branch icon, `owner/repo · branch`,
  click copies the remote). Repo hides first, then the name truncates; the centered wordmark
  (app icon in front of `Petard`) and the drag gap are never crowded.
- **Back / Forward (title bar, after the sidebar toggle):** two chevron tool buttons over page
  history (`crate::nav_history`): every page change is recorded, whatever caused it. Also
  `Alt+Left` / `Alt+Right` (not while typing, never AltGr) and the mouse side buttons. A page
  with its own history (Memory addresses) takes the step first via `nav_history::mark_handled`.
  The buttons grey out when there is nowhere to go.
- **Title bar groups:** buttons inside a group are 4 pt apart, groups are 16 pt apart, on both
  sides. Left: the menu; navigation (sidebar toggle, Back, Forward); project and
  repository. Right: status (sandbox, connection); Settings; the dock tabs; then 8 pt and the
  window caption buttons.
- **Title bar icon size:** the right-hand icons (status, Settings, dock tabs) share one 1.4 pt
  stroke (`icons::TITLEBAR_ICON_STROKE`) and fit a box of about 15 x 14 pt, snapped to pixel
  centers.
- **Sandbox and connection status (title bar, before Settings):** two tool buttons like the
  others: a vector shield (sandbox and host guard) and a vector server stack (surface link),
  muted ink, `caption_hover` on hover. Healthy draws nothing extra. Otherwise an attention dot
  is cut out of the icon's top-right corner: `shell::ATTENTION_WARN` (amber, as on the dock
  tabs) when it works but needs a look (guard off or mismatched, reconnecting, direct host),
  `shell::ATTENTION_ERROR` (rose) when it does not (unreachable, offline). The tooltip's first line names the state (`Sandbox: ...`,
  `Connection: ...`); click opens connection settings. No colored glyphs or bare dots.
- **Agent tabs:** one recessed segmented track (`INSET_BG`), raised violet-tinted active segment
  that glides between tabs (snaps under reduced motion), status glyph per tab, close icon
  (`GlyphIcon::Close`) on hover. Tabs that do not fit before the right-hand buttons scroll
  sideways in the track (see Tab strips); the active tab scrolls into view. No `+` segment until local agent tabs have a backend. Each agent the Coordinator
  spawns gets its own tab, which shows that agent's chat (its task, every tool call, its
  report) in the normal stream; the tab stays after the agent finishes and can be closed then
  (it comes back if that agent runs again). Its composer says messages go to the
  coordinator. The agent cards in the Coordinator's reply have an **Open chat** ghost button
  that switches to that tab.
- **Tab strips** (agent tabs, Terminal sessions, segmented controls): always one row, never a
  second. Tabs that do not fit scroll sideways inside the strip with the mouse wheel while the
  pointer is over it (vertical wheel, Shift+wheel and trackpad swipes alike), with no scroll
  bar and no overflow menu; an optional fade marks a cut-off edge. A newly active tab, or the
  active tab after the strip changes size, scrolls into view. Tabs and segments scrolled out
  of view keep their focusable, accessible widgets, and one that takes keyboard focus scrolls
  into view. Build them from `themed_tab_strip` / `TabStripScroll`, and compact tabs from
  `themed_tab`.
- **Terminal dock:** the header is the compact `Terminal` title (its icon, named for screen
  readers), the session tabs taking all the remaining width (newest first, a status dot and a
  short title from the program on, the whole command in the tooltip; a finished session's dot
  turns into a close icon on hover or selection), the settings gear, Expand and Collapse.
  Under it one status line: exit status left; Stop, Fetch, Find, Copy and Clear right. Under
  that, the whole command exactly as it runs (`VAR=value` settings, `env` and the program's
  directory included), wrapping to up to three lines before `…`, with the full text in the
  tooltip. Nothing in it can hide: line breaks show as `\n`, invisible characters (zero-width,
  BOM, bidi controls, separators, non-ASCII spaces) as `\u{…}`, and a run of spaces as
  `·×N`. The gear opens the prompt policy in a movable `themed_modal` window
  (X or Esc closes it; it reopens where it was moved for the session).
- **Panel alignment:** every page island and the side dock's top island start at the same top
  edge and end at the same bottom edge. A panel's header row sits inside its top island, never
  above it on the shell backdrop. The chat header and the dock header use the same
  `ISLAND_HEADER_INSET_X` / `_TOP` padding, so the two rows line up.
- **Chat island:** borderless, symmetric `R_ISLAND` corners (the shared 8 pt island radius),
  full page height with the header row inside its top edge, content clipped to the island.
  Matching fade scrims at both scroll edges: top (inset from the rounded corners) once scrolled
  down, bottom (just above the composer) whenever more transcript is below.
- **Collapsible rows:** thought rounds and the tool-call group share `SUMMARY_ROW_H`.
- **Streaming stability:** content that streams or reveals must never make the transcript jump.
  The live (latest) round renders in a fixed `LIVE_ROUND_BODY_H` window pinned to its newest
  lines with a top fade; finished rounds become collapsed rows, so each round adds one row. The
  tool-call group never auto-expands while steps run; its header carries the live state (amber
  count + running tool name). The live assistant turn holds its height for a moment when its
  content gets shorter, then eases the slack out, so it never jumps and never leaves blank space.
  Indicators that appear while revealing (typing bar) reserve their space even when hidden.
- **Working state** (`chat::working::paint_working_pill`): 32 pt flat `SURFACE_1` capsule with the
  control border; the real Petard mark (from `assets/petard-logo.svg`) inside a thin orbit ring
  with a fading violet comet (1.25 s per revolution); the status line in `TEXT_SECONDARY` with a
  soft `TEXT_HEADING` shimmer sweep; muted monospace elapsed timer. No glow, color cycling,
  particles or lightning. Reduced motion parks the comet at 12 o'clock and turns the shimmer off.
- **Side dock (right):** one resizable panel (`crate::dock`) hosting tool tabs; Human Review is
  the first tab, a terminal and others follow. Collapsed, it is a 40 pt rail of
  28 pt icon buttons (kit icon-button look: muted vector icon, `CONTROL_BG` on hover), one
  per tab and nothing else: no chevrons, counts or text. Review's icon is the file-changes
  glyph (one rounded square with `+` over `-`). A tab's only badge is an
  attention dot cut out of the icon's top-right corner: violet when changes wait for review,
  breathing while they are unseen. Clicking a tab icon opens the dock on that tab.
  Open, a header row inside the tab's top island shows only the open tab (icon + title, raised
  with the control border, status dot), with Expand and Collapse on the right. The other tabs are switched
  from the title bar, so the header doesn't repeat them.
  Tabs never draw their own expand/collapse or title chrome. `Ctrl+Alt+B` toggles the dock; the
  mode, width and active tab persist. A new tab adds a `DockTab` variant, its icon, its body and
  its attention rule.
- **Document Markdown** (`crate::markdown_doc`, the Facts preview of `.md` / `.mdc` files):
  CommonMark plus GitHub tables, task lists, strikethrough and footnotes, front matter
  hidden. Chat palette: `TEXT_HEADING` headings (21 / 17.5 / 15 / 13.5 pt), `TEXT_PRIMARY` body
  at 13 pt, violet underlined links, `INSET_BG` code wells with chat syntax colors and a
  horizontal scroll, `SURFACE_1` tables, violet quote bar, vector bullets and task boxes.
  Text stays selectable. Links to other Facts items open in place; web links open the browser.
- **Facts groups:** Guidelines, Rules, Commands, Agents, Docs, Tools. Docs (`README.md`, other
  root Markdown, `docs/**`, `doc/**`) are linked automatically and offered to the agent on
  request. Agents are the worker roles the Coordinator can spawn (`facts::agents`, derived from
  `multiagent`'s live policy): row pill `lease` / `writes` / `read`; detail shows the system
  prompt guidance, the allowed tools (chips open the tool) and runtime limits.
- **Popups (file viewer, thinking trace):** `SURFACE_1` card, `INSET_BG` body. Scrollable code
  uses solid (non-floating) scroll bars and an exact clip so text never paints under bars or
  outside the well; long lines scroll horizontally with a pinned line-number gutter.
- **Dialogs:** `shell::themed_modal` (or `shell::modal_chrome` inside `modal_shell_frame` for a
  dialog that owns its own scrim): `SHELL_BG` shell, 44 pt header with the 15 pt title and a
  vector close X, the body in an inset `bg_island` island. Confirmations put the danger action
  right, then Cancel. Never ship a bare egui `Window` or a bordered `bg_panel` card. A dialog
  with its own body layout (Settings' rail + island) still takes its header from
  `shell::modal_header`. Every dialog, flow sheet and drawer dims the window with the one
  `shell::MODAL_BACKDROP`.
- **Popovers, menus and toasts:** `shell::popover_frame(margin)`: `SHELL_BG`, island radius,
  no border or shadow (the transport Stop/Reset/step-mode popovers, the File and recent-projects
  menus, the memory guard and graph-node popovers, the settings toast). A toast marks its tone
  with a dot, not a colored border. The composer's `/`, `@` and model menus keep the Agents chat
  palette (`SURFACE_2` card).
- **Movable popups:** every dialog and popover moves by dragging its header
  (`shell::popup_drag_handle`, offset from `popup_offset` / `keyed_popup_offset`); the header's
  buttons stay clickable on top of the handle. Anchored popovers (graph node, memory guard)
  return to their anchor for a new target. Settings is the one fixed dialog.
- **Bottom bar (right corner):** the activity slot (see 8); the pending-write inspect button
  appears only at a write gate.

---

## 8. Feedback and activity

- Results of actions go to the **activity feed** (`crate::activity::post`), shown in the bottom
  bar's right corner for ~6 s with a history list (last 12, with ages). The newest entry slides
  up and fades in when posted, and slides down and fades out when its time is up (0.2 s, eased;
  it snaps under reduced motion). Hovering holds it. File entries reopen the file; entries with
  a link (a pull request) open it in the browser.
- **Errors live in the bottom bar.** A failed action (a send, a save, a summarize, a guard, a
  Go-to that finds nothing) is posted with `crate::activity::error`, never painted inline in
  the page. It shows as a rose pill (`ATTENTION_ERROR` icon and border, light rose fill, ink
  text) with a close button, for ~12 s, and stays in the history. Inline error text is kept
  only for state that belongs where it is: a page that is offline or empty, a field's
  validation next to its input, per-row status, a modal's own result (Settings tests).
- **A lost host connection** is the title bar's connection icon (rose dot) while it lasts, plus
  one bottom-bar error per outage naming the host (`Lost connection to the host (addr)`), never
  a raw transport error or a strip above the page. A turn the host ended with an error is
  posted once the same way.
- Post only what the user cannot already see: copies, attachments, opened files, queued
  messages, rebuilds, run notices, pauses, warnings, review and export results (approved, rejected,
  exported, revision deleted, constraints, snapshots, a new revision
  proposed for review) and Facts results. Do not post visible navigation
  (opening Settings, switching tabs, starting a new chat).
- Kinds: `Done` (green check), `File` (teal page), `Warn` (yellow `!` ring: needs attention,
  nothing failed), `Error` (rose `!` ring in a rose pill), `Info` (violet dot).
- No floating toasts or result lines inside content islands: panes keep only state that
  needs action there (the stale-approval banner, inline forms).

---

## 9. Motion

- Animations are short (about 0.16 s) and only between real state changes (tab indicator,
  meters). No idle shimmer.
- Always respect `motion::reduce_motion()`: snap instead of animating, static instead of
  spinning.

---

## 10. Accessibility

- Every icon-only control has a tooltip and an accessible label (`resp.widget_info(...)`).
  Tests find icon-only buttons by those labels (`palette::accessible_labels`).
- Focus is always visible (`ACCENT_FOCUS` border).
- Disabled controls explain why in their tooltip.

---

## 11. Testing the design

- UI tests assert tokens, not pixels: fills, border colors and widths, radius, height, and
  that old colors are absent.
- When changing a surface, extend its existing layout/paint test rather than deleting it.
- The glyph scan test (section 5) and per-surface "uses the chat control kit" tests must stay
  green.

---

## 12. Changing these rules

Design changes start here: update this document and the shared tokens/kit in the same PR,
then migrate surfaces. Do not introduce a surface-specific palette or control style.
