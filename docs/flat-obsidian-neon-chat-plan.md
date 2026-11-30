# Flat Obsidian-Neon Chat Refactoring Plan

Reference mockup: [`docs/flat-obsidian-neon-chat.html`](flat-obsidian-neon-chat.html)
Companion specs: [`docs/islands-design-guideline.md`](islands-design-guideline.md), [`docs/multiagent-coordinator-plan.md`](multiagent-coordinator-plan.md), [`docs/engineering-guidelines.md`](engineering-guidelines.md)
Status: **Implemented & Verified** (`cargo fmt --check`, zero clippy warnings across `crates/ui/src/chat/`, `petard-ui` 623/623 tests passing, `petard-host` 334/334 tests passing with clean env)

---

## 1. Scope & Guiding Principles

This refactoring transforms Petard's Agents/Chat surface (`crates/ui/src/chat/`, ~14.5k LOC across 15 modules, plus targeted `crates/ui/src/{main,theme,shell,icons,widgets,workspace_ui}.rs` and `crates/host/src/` extensions) into the **Flat Obsidian-Neon** architecture defined in `docs/flat-obsidian-neon-chat.html`.

This is **both a visual/UX overhaul and a functional upgrade**. Every control in the mockup must map to real Petard behavior—no dead buttons, no fake toasts, and no regressions to existing Petard invariants:

1. **Zero-Border Tonal Hierarchy:** Separate surfaces exclusively through stepped obsidian tones (`#14151e` shell -> `#08090d` recessed well -> `#11131b` surface-1 -> `#171a25` surface-2 -> `#202433` surface-3, plus `#0b0d13` nested inset wells) and flat semantic tints. Eliminate stray 1 px strokes at rest across all chat cards, chips, pills, tool groups, code wells, and menus.
2. **Preserve Core Petard Invariants:**
   - **Exclusive Single-Debugger Lease:** Multi-agent tabs never weaken host/control lease enforcement; the active lease holder (`DBG`) is clearly badged on its tab.
   - **Human Gates Stay HTTP-Only:** Inline Mutation Gate approval cards (`gate_card.rs`), gate resolution audit pills, and Human Review projection workflows remain intact and restyled to the flat palette.
   - **Performance & Accessibility:** Maintain 60 fps viewport culling (`CULL_THRESHOLD = 100`), DPI-accurate logical-point hit-testing (100% / 125% / 150% / 200%), keyboard navigation (`Enter` send/queue, `Ctrl+Enter` steer, `Shift+Enter` newline, `Esc` popovers), and `PETARD_UI_REDUCE_MOTION=1` static fallbacks.
   - **Preserve Existing Uncommitted Work:** Keep `crates/ui/src/chat/reveal.rs` (incremental text reveal + Skip) and active `review/steer.rs` integration intact throughout every phase.

---

## 2. Target Architecture & Token System

### 2.1 Flat Obsidian-Neon Chat Palette (`crates/ui/src/chat/palette.rs` — new module)

Centralize all chat surface, text, semantic tint, and radius constants so every chat submodule pulls from one source of truth (aligned with `shell::SHELL_BG` and `theme::Tokens`):

| Token | Hex / Value | Usage |
| --- | --- | --- |
| `SHELL_BG` | `#14151E` | Outer chat shell / top agent bar backdrop (harmonized with `shell::SHELL_BG`) |
| `WELL_BG` | `#08090D` | Deep recessed main chat island canvas |
| `SURFACE_1` | `#11131B` | Cards, tool groups, artifact cards, console strips, live status pill, composer box, rail step buttons |
| `SURFACE_2` | `#171A25` | User bubble, elevated pills, context chips, inline code, hover lift on `SURFACE_1`, rail preview, jump-live pill, slash palette |
| `SURFACE_3` | `#202433` | Hover states on `SURFACE_2`, selection popover, flat toast |
| `COMPOSER_FOCUS_BG` | `#131620` | Subtle flat surface step-up when composer has keyboard focus (no harsh border) |
| `INSET_BG` | `#0B0D13` | Nested code/diff/JSON wells, image well, rail track well, composer input well, segmented track |
| `TEXT_PRIMARY` | `#E4E7F0` | Primary prose, bubbles, tool names |
| `TEXT_SECONDARY` | `#98A0B5` | Summaries, snippets, secondary button labels |
| `TEXT_MUTED` | `#5C637A` | Timestamps, ms counters, hints, inactive tabs |
| `VIOLET_SOLID` / `TEXT` / `TINT` / `TINT_HI` | `#7C4DFF` / `#C4A5FF` / `#1D1833` / `#272045` | Brand accent, `+ Agent`, Diff/Popup pills, active segment, reply bar, selection chips, rail lens |
| `TEAL_TEXT` / `TINT` / `TINT_HI` | `#5EEAD4` / `#0F2326` / `#143035` | Clickable inline file chips, memory address links, rail user ticks |
| `GREEN_TEXT` / `TINT` | `#34D399` / `#10261E` | Ok dots, pass pills, `+` diff stats & line tint (`rgba(52,211,153,0.09)`) |
| `AMBER_TEXT` / `TINT` / `TINT_HI` | `#FBBF24` / `#262012` / `#332A16` | Running dots, live rail pip, `⚡ Rebuild` / `⚡ Launch` pills |
| `ROSE_TEXT` / `TINT` / `TINT_HI` | `#FB7185` / `#28141C` / `#361924` | Error dots/tags, `-` diff stats & line tint (`rgba(251,113,133,0.09)`), stop button |
| Radii | `R_ISLAND=12`, `R_CARD=10`, `R_CTRL=7`, `R_CHIP=5` | Consistent corner geometry across all chat widgets |

### 2.2 Module Map (`crates/ui/src/chat/`)

Existing modules kept and refactored, plus focused new modules to avoid monolithic files:

- **New `palette.rs`** — Flat obsidian-neon color/radius/spacing tokens & reusable borderless pill/dot/badge paint helpers.
- **New `flame.rs`** — Procedural animated burning flame + 4-phase color cycle (4.5s) + synced lightning arcs + rising embers + localized radial ambient illumination, in both **full** (22×28 live status pill) and **mini** (13×17 active agent tab) sizes, with `reduce_motion()` static fallback.
- **New `rail.rs`** — Rust-native Semantic Turn-Rail Scrollbar (top/bottom `▲`/`▼` prompt steppers, hover-widening 18->21pt track, user ticks, assistant spans, diff/err/pass/live pips, viewport lens, floating 256pt hover preview card, click-to-jump + turn-flash + drag-to-scrub, logical-point DPI-safe hit-testing).
- **New `artifacts.rs`** — Inline Diff Artifact cards (`+N -M`, `#0b0d13` diff well, `Diff View` + `Copy`), Image/SVG Artifact cards (ambient-lit preview well, `SVG · Transparent` badge, `Open Popup`), responsive 2-column `1.35fr 1fr` grid (>=720pt) / 1-column stack (<720pt), and Console/Build/Test result strips (`exec_build` / `exec_test` with `exit=0 · 1.4s` pass pill + `⚡ Launch` / `Console` actions).
- **New `popups.rs`** — Borderless floating modals owned by `ChatViewState`: Thinking Trace popup, Image/SVG Lightbox popup, and lightweight File/Selection Viewer popup (with "Attach selection to Chat" action).
- **New `selection.rs`** — Timeline text-selection detection + floating `↩ Reply` / `Copy` popover (`sel-popover`) + reply-quote state management.
- **New `tabs.rs`** — Multi-agent top bar model & state (Primary Coordinator tab + delegated worker tabs + multi-session agent tabs, `+ Agent`, close `×`, active well-blend styling, live target & exclusive Debugger Lease indicator).
- **Refactored `mod.rs`, `layout.rs`, `header.rs`, `stream.rs`, `timeline.rs`, `markdown.rs`, `composer.rs`, `chips.rs`, `popover.rs`, `queue.rs`, `gate_card.rs`, `client.rs`, `welcome.rs`**.

---

## 3. Phased Implementation Plan

Implement in **9 self-contained, testable phases**. Each phase compiles cleanly and passes `cargo test`, `cargo clippy -- -D warnings`, and `cargo fmt --check` before moving to the next.

---

### Phase 1 — Flat Obsidian-Neon Tokens, Shell-Outside-Well Geometry & Zero-Stroke Audit

**Goal:** Establish the exact tonal stack (`#14151e` shell -> `#08090d` recessed well) and eliminate border leaks before layering new interactive widgets.

**Files:**
- `crates/ui/src/chat/palette.rs` *(new)*
- `crates/ui/src/chat/layout.rs`
- `crates/ui/src/chat/mod.rs`
- `crates/ui/src/chat/timeline.rs`
- `crates/ui/src/chat/markdown.rs`
- `crates/ui/src/chat/stream.rs`
- `crates/ui/src/chat/composer.rs`
- `crates/ui/src/chat/gate_card.rs`
- `crates/ui/src/chat/queue.rs`
- `crates/ui/src/theme.rs` (carefully zero stray widget strokes while preserving all existing scrollbar/focus unit tests)

**Details:**
1. Create `chat/palette.rs` with all tokens from §2.1 plus pure helpers: `flat_pill`, `semantic_dot`, `flat_tag`, `diff_line_tint`, `subtle_action_button`, `hover_lerp`.
2. Update `chat/layout.rs`:
   - Split the Agents page into **outer top bar (`AGENT_BAR_H = 36.0`) directly on the shell backdrop** + `8.0` pt vertical gap + **recessed `#08090d` chat well (`R_ISLAND = 12`)** containing `timeline_stage` (stream + right-hand 34 pt `rail_column`) and bottom `composer_wrap` (`padding: 0 12 12`).
   - Raise readable content column cap from `760.0` to `840.0` (`COL_MAX = 840.0`, shell cap `980.0`) so side-by-side `artifact-grid` (`1.35fr 1fr`) breathes naturally in `Wide` tier while staying responsive in `Medium` and `Compact` tiers.
3. Zero-Stroke Audit:
   - `timeline.rs`: Remove `Stroke::new` on thinking panel, tool-group card, expanded tool detail well, and link chips. Replace with `#11131b` / `#0b0d13` tonal nesting.
   - `markdown.rs`: Replace bordered file chips (`stroke`) with borderless `TEAL_TINT` / `TEAL_TEXT` pills (`R_CHIP = 5`); replace bordered inline code / deep links / code fences with borderless `SURFACE_2` / `INSET_BG` containers.
   - `stream.rs`: Remove strokes on `steer_pill`, `render_gate_resolutions`, and `jump_pill`; update user bubble fill from `#141923` to `SURFACE_2` (`#171a25`) with corner radii `(11, 11, 4, 11)`.
   - `composer.rs`: Replace hard focus border with `COMPOSER_FOCUS_BG` (`#131620`) step-up; remove stroke on stop button (`ROSE_TINT` fill + `ROSE_TEXT` inner square) and popovers.
   - `theme.rs`: Ensure `visuals.widgets.active.bg_stroke`, `hovered.bg_stroke`, `inactive.bg_stroke`, and `selection.stroke` default to `Stroke::NONE` without regressing `scrollbar_theme_tokens_override_egui_light_grey_defaults`.

**Verification:**
- Unit tests in `layout.rs` for new top-bar + well + rail-column geometry across Wide/Medium/Compact and minimized widths.
- Unit test verifying zero strokes on default `theme::apply` widget visuals.

---

### Phase 2 — Animated Burning Flame + Synced Lightning & Ambient Illumination (`flame.rs`)

**Goal:** Deliver the signature Petard live burning flame with 4-phase color cycling, synced lightning arcs, rising sparks, and localized radial ambient illumination — in pure Rust/egui with DPI sharpness and reduced-motion compliance.

**Files:**
- `crates/ui/src/chat/flame.rs` *(new)*
- `crates/ui/src/chat/stream.rs` (integrate `LiveStatusPill`)
- `crates/ui/src/motion.rs` (if helper needed for multi-phase cycles)

**Details:**
1. **Color-Cycle Clock (`FlamePalette::at(time_s: f64)`):**
   - Exact 4.5s loop with smooth cosine/ease-in-out interpolation between the 4 keyframes from `flat-obsidian-neon-chat.html`:
     - `0.00` (0%): Violet (`outer #e3b8ff -> #b975f5 -> #621db3`, `core #edd1ff -> #cf94ff -> #9e54e8`, `arc #f2dcff`, `aura rgba(185,117,245,0.72)`)
     - `0.33` (33%): Crimson/Rose (`outer #ff85b3 -> #e63973 -> #8a1246`, `core #ffd6c9 -> #ff758f -> #c9184a`, `arc #ff9ec0`, `aura rgba(255,105,155,0.76)`)
     - `0.62` (62%): Solar Orange (`outer #ffbd59 -> #ff5e1a -> #a81523`, `core #fff3b0 -> #ffaa33 -> #ff4d00`, `arc #ffe184`, `aura rgba(255,155,64,0.82)`)
     - `0.82` (82%): Magenta (`outer #f285d0 -> #b832a8 -> #6a147a`, `core #ffc8e6 -> #d66ef5 -> #8a2be2`, `arc #f7b8eb`, `aura rgba(226,112,235,0.74)`)
2. **Flame Geometry & Layer Animation:**
   - Parse or encode the 3 exact SVG flame silhouettes (`outer`, `mid`, `core`) from `flat-obsidian-neon-chat.html` (`viewBox="-35 -55 270 345"`) as tessellated 2D polygon rings (or pre-triangulated vertical-gradient `egui::epaint::Mesh` transformed each frame with `outerBurn` 1.8s, `midBurn` 1.35s, `coreBurn` 1.05s scale/skew matrices around pivot `(100, 255)` / `(100, 250)`!).
   - Vertex-colored `Mesh` gives true 3-stop vertical gradients (`top`, `mid`, `bot`) at arbitrary DPI with zero per-frame SVG re-rasterization cost!
3. **Ambient Radial Illumination & Lightning Flash Pool:**
   - Paint soft concentric/radial fan `Mesh` (center alpha -> edge 0 alpha) behind the flame (`flame-aura`, 1.65s pulse) and inside the pill (`livePillLuminate` anchored at `(22pt, center_y)`).
   - Paint 3 staggered jagged lightning polylines + fork branches (`arc-1` 2.8s, `arc-2` 3.3s +0.7s, `arc-3` 2.4s +1.35s) using partial-path length interpolation to reproduce the `stroke-dashoffset` strike & double-flicker envelopes, driving a synchronized `lightningAmbientSurge` radial flash pool!
   - Paint 4 rising ember circles (`spark-1..4`, staggered 1.5s–2.1s rise/drift/scale-down/fade).
4. **Two Render Variants:**
   - `paint_live_status_pill(ui, time_s, status_text, elapsed_text, reduce_motion)` — full pill (`r=999`, `22×28` flame stage, localized pill illumination, status text, tabular elapsed timer `2.2s`).
   - `paint_tab_flame(painter, rect, time_s, reduce_motion)` — mini `13×17` outer+core flame with subtle 22pt pulsing radial aura for the active/running Agent Tab.
5. **Reduced Motion & Repaint Budget:**
   - When `reduce_motion == true`: freeze at `t = 0.0` (violet keyframe), hide lightning arcs/sparks, draw calm static halo, do not schedule repaints.
   - When `reduce_motion == false`: schedule `ctx.request_repaint_after(motion::PULSE_REPAINT)` (~30 Hz) only when visible.

**Verification:**
- Pure unit tests for `FlamePalette::at` keyframe continuity (wrapping `t=0.0` == `t=4.5`), lightning strike envelope bounds `[0.0, 1.0]`, spark trajectories, and zero-NaN mesh vertices across 100%/125%/200% DPI.

---

### Phase 3 — Multi-Agent Top Bar & Thread/Worker Switching (`tabs.rs` + `header.rs` + host endpoints)

**Goal:** Replace the old in-island session strip with the shell-level Multi-Agent Top Bar supporting switching between the primary Coordinator thread, live delegated worker agents, and additional spawned agent sessions.

**Files:**
- `crates/ui/src/chat/tabs.rs` *(new)*
- `crates/ui/src/chat/header.rs` (refactor or delegate to `tabs.rs`)
- `crates/ui/src/chat/mod.rs`
- `crates/ui/src/chat/client.rs`
- `crates/ui/src/workspace_ui.rs`
- `crates/ui/src/main.rs`
- `crates/host/src/main.rs` & `crates/host/src/multiagent.rs` (thread/worker transcript query endpoints)

**Details:**
1. **Top Bar Visuals (`agent-bar`):**
   - Sits directly above the recessed `#08090d` well (`height: 36pt`, `gap: 8pt`).
   - Horizontal scrollable tab strip (`agent-tabs`, scrollbar hidden) + `+ Agent` solid violet pill (`#7c4dff`, white semibold text) on the left; `Export` (and `Init Chat` when no project) flat pill buttons (`#1b1d29`, hover `#242737`) on the right.
   - Each tab displays:
     - Active/running primary/worker tab -> mini animated flame (`flame::paint_tab_flame`), else status dot (`ok` green, `run` pulsing amber, `err` rose, `idle` `#464c61`).
     - Tab label (e.g. session/task name or worker task summary).
     - Monospace role tag (`Coordinator`, `Coder`/`Editor`, `Runner`/`Verifier`, `Debug`/`Debugger`, `Research`, `Ready`), plus `DBG` violet indicator on whichever tab currently holds the exclusive Single-Debugger Lease.
     - Hover/active `×` close button (disabled/hidden when only 1 tab remains; closing a running worker tab prompts/cancels via `cancel_agent` or detaches view).
   - Active tab background matches `WELL_BG` (`#08090d`) so it visually seats into the chat island.
   - Preserve live target status pill (compact green-dot pill in `bar-actions` next to `Export` so clicking still opens Memory!).
2. **Functional Multi-Tab Backing:**
   - **Delegated Worker Inspection:** Every worker reported in `RunSnapshot.agents` automatically appears as a live tab (e.g. `exec_test · widgets [Runner]`, `Memory & IR Trace [Debug]`). Clicking a worker tab switches the timeline to that worker's structured activity/transcript (or filters `messages`/`delegations` + host `GET /api/agents/:agent_id/log` endpoint added to `crates/host/src/main.rs` & `multiagent.rs`).
   - **Independent Agent Threads (`+ Agent`):** Clicking `+ Agent` creates a new named conversation thread in `petard-host` (`POST /chat/threads` returning `{ thread_id, title, role }`, `GET /chat/threads`, `POST /chat/threads/:id/select`, `DELETE /chat/threads/:id`) while keeping backward compatibility with existing single-thread `GET /chat` / `POST /chat` (defaulting to the active thread). Each tab retains its own draft, reply quote, chip shelf, and scroll position in `WorkspaceUi`.
   - **Single-Debugger Lease Safety:** Only the active Coordinator or its delegated `Debugger` worker may hold the lease; idle/background threads cannot mutate ptrace state concurrently.

**Verification:**
- Host unit tests for `/chat/threads` CRUD + worker log endpoint + backward-compatible `/chat`.
- UI unit tests for tab layout, overflow clipping, close-last-tab guard, active tab highlight, and DBG lease badge placement.

---

### Phase 4 — Rust-Feasible Semantic Turn-Rail Scrollbar (`rail.rs`)

**Goal:** Replace the generic egui scrollbar on the chat stream with the interactive Semantic Turn-Rail Scrollbar, hover preview card, prompt stepping, turn-flash, and `↓ Live` pill.

**Files:**
- `crates/ui/src/chat/rail.rs` *(new)*
- `crates/ui/src/chat/stream.rs`
- `crates/ui/src/chat/mod.rs`

**Details:**
1. **Turn Index Construction (`TurnRailModel`):**
   - Built each frame from `messages` + `StreamState.measured_heights` (so it stays 100% accurate even when viewport culling is active above 100 messages!).
   - Each `TurnRailEntry` captures:
     - `index` (1-based display turn number), `msg_idx`, `msg_key`, `is_user`
     - `top_y`, `height`, normalized `top_frac`, `height_frac`
     - Semantic flags: `has_diff`, `diff_label` (`"+142 -18"`), `has_err`, `has_pass`, `is_live`
     - `snippet` (user bubble text, or first prose paragraph / live status text for assistant)
2. **Rail Column Layout (`34pt` wide, right edge of `timeline_stage`):**
   - Hide the default egui vertical scrollbar on `ScrollArea` (`.scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)`).
   - Top `▲` button (`20×18`, `SURFACE_1`, hover `SURFACE_2` + `VIOLET_TEXT`) -> `step_user_prompt(-1)`.
   - Central `rail_track`: `18pt` logical width at rest, smoothly lerping to `21pt` on hover/drag; `INSET_BG` (`#0b0d13`) -> `#0e1018` fill, pill radius `9pt`.
   - Bottom `▼` button -> `step_user_prompt(+1)`.
3. **Markers & Viewport Lens (painted in logical points):**
   - **User tick:** `height = 3.5pt`, `x = track.left + 3 .. track.right - 5`, teal `rgba(94,234,212,0.72)` (active -> `TEAL_TEXT` + `4.5pt` height).
   - **Assistant span:** `width = 3pt`, `x = track.left + 4`, muted `rgba(152,160,181,0.16)` or diff-violet `rgba(124,77,255,0.45)` (active -> `VIOLET_TEXT`).
   - **Status pips:** right edge (`track.right - 5.5`), 2.5pt radius circles for `err` (`ROSE_TEXT`, ~45% down turn capped at 54pt), `pass` (`GREEN_TEXT`, near bottom), and pulsing 3pt `live` (`AMBER_TEXT`).
   - **Viewport lens:** `lens_h = (viewport_h / content_h * track_h).max(24.0)`, `lens_top = scroll_frac * (track_h - lens_h)`, fill `rgba(124,77,255,0.15)` (hover/drag `0.24`), plus crisp `2.5pt` right-edge accent bar (`VIOLET_TEXT`).
4. **DPI-Safe Hit-Testing & Interactions:**
   - Allocate track hit-box using logical points with `Sense::click_and_drag()` (never manually multiply/divide by `pixels_per_point`).
   - **Hover:** Compute nearest/containing `TurnRailEntry` at `pointer_pos.y - track_rect.top()` and render floating `256pt` `rail-preview` card (`Area` on `Order::Tooltip`, `SURFACE_2` fill, subtle shadow, clamped vertically within rail bounds, positioned `40pt` left of right edge) displaying `#N · You/Petard`, semantic badges (`diff`, `err`, `pass`, `live`), and 2-line clamped snippet.
   - **Click (`|drag_dy| <= 3.0`):** Jump timeline to `entry.top_y - 14.0` (smooth lerp when `!reduce_motion`, instant when `reduce_motion`), trigger `turn_flash: Option<(String, Instant)>` (0.9s decaying `rgba(124,77,255,0.14)` overlay on the target turn!).
   - **Drag (`|drag_dy| > 3.0`):** Continuously scrub `scroll_offset_y = drag_start_scroll + (dy / max_lens_travel) * max_scroll`, unpinning `pin_to_bottom`.
5. **Jump-to-Live Pill (`↓ Live`):**
   - Shown when `dist_from_bottom > 110.0`, anchored bottom-right (`right: 42pt` inside `timeline_stage`, `bottom: 14pt`) so it never overlaps the rail.
   - Flat `SURFACE_2` pill (`r=999`, hover `VIOLET_TINT_HI`), pulsing amber dot (or cyan dot when new output arrived) + `↓ Live`.

**Verification:**
- Unit tests in `rail.rs` for: marker coordinate normalization, 125% & 150% DPI logical hit-testing (`rail_hit_test_125_dpi`), click vs drag 3pt threshold, `step_user_prompt(-1/+1)` boundary clamping, preview card Y-clamping, and viewport-culled height sum accuracy.

---

### Phase 5 — User Turn, Selection Cards, Reply Quotes & Text-Selection Popover

**Goal:** Implement the complete right-aligned User Turn UX, structured code/memory Selection Cards, threaded `↩ Reply` quoting, and the floating timeline text-selection popover.

**Files:**
- `crates/ui/src/chat/selection.rs` *(new)*
- `crates/ui/src/chat/stream.rs`
- `crates/ui/src/chat/chips.rs`
- `crates/ui/src/chat/client.rs`
- `crates/ui/src/chat/composer.rs`
- `crates/host/src/main.rs` (optional structured `reply_to` & `attachments` fields on `ChatMessage` and `POST /chat`, backward-compatible)

**Details:**
1. **Structured User Metadata (`ChatMessage` extensions, backward-compatible via `#[serde(default)]`):**
   - `reply_to: Option<ReplyQuote>` (`{ author, snippet, target_msg_id }`)
   - `selections: Vec<SelectionAttachment>` (`{ path, start_line, end_line, snippet, kind }`)
   - Host `POST /chat` accepts optional `reply_to` and `attachments`/`selections`, stores them on the `ChatMessage`, and injects clean context into the LLM turn prompt (while keeping the user bubble text clean instead of dumping raw `[attached ...]` fences into the visible bubble!).
   - Fallback parser in `client.rs` also detects legacy `[attached ...]` prefixes on older saved transcripts so existing history renders cleanly.
2. **User Turn Rendering (`stream.rs`):**
   - Right-aligned `user-stack` (`max-width: 76%`, `gap: 6pt`):
     1. Optional `reply-quote-tag`: single-line truncated `VIOLET_TINT` pill (`↳ Replying to Petard: "..."`, clicking jumps to and flashes `target_msg_id` if present!).
     2. Optional `selection-card`(s): `SURFACE_1` (`r=10`) with `VIOLET_TINT` header (`⌖ Selection · path :start–end` + `Open Tab` pill button -> dispatches `ChatAction::OpenFile { path, line }`) and `INSET_BG` monospace code preview (clamped to e.g. 6 lines with expand toggle).
     3. `user-bubble`: `SURFACE_2` (`#171a25`), corners `(11, 11, 4, 11)`, padding `10×14`, `13.5pt` `#e4e7f0`.
     4. Hover-brightened `msg-actions` row beneath bubble (`0.48` alpha at rest -> `1.0` when turn rect hovered): `↩ Reply`, `Reuse`, `Copy` (`Copied ✓` 1.3s flash).
3. **Floating Text-Selection Popover (`selection.rs`):**
   - Enable selectable labels (`ui.style_mut().interaction.selectable_labels = true`) inside the timeline stream.
   - Track non-empty label text selection across frames (`egui::text_selection::LabelSelectionState` / pointer-up release after drag on timeline prose/bubbles).
   - When selected text `trimmed.chars().count() > 3`, show floating `SURFACE_3` popover (`r=8`, `padding: 4`, `Order::Foreground`) anchored above the selection rect (`x >= 16`, `y >= 12`):
     - `↩ Reply` (violet pill) -> sets `composer.reply = Some(ReplyQuote { author: "Selection", snippet: first_90_chars, target_msg_id })`, focuses composer, clears selection.
     - `Copy` (flat pill) -> copies exact selection to clipboard, clears selection, triggers toast `→ clipboard.copy(selection)`.
   - Dismisses on Escape, scroll, or outside click.

**Verification:**
- Unit tests for `ReplyQuote` / `SelectionAttachment` serde roundtrip + legacy prompt fallback + selection popover clamping/dismissal.

---

### Phase 6 — Assistant Turn Overhaul: Inline Header, Tool Groups, Artifacts Grid, Console Strips & Footer

**Goal:** Elevate every Assistant Turn to match the flat obsidian-neon mockup with rich, clickable IDE-connected cards.

**Files:**
- `crates/ui/src/chat/artifacts.rs` *(new)*
- `crates/ui/src/chat/stream.rs`
- `crates/ui/src/chat/timeline.rs`
- `crates/ui/src/chat/markdown.rs`
- `crates/ui/src/chat/client.rs`
- `crates/host/src/turn.rs` (populate lightweight `artifacts` / `console_results` metadata on `ChatMessage` from `workspace_patch`, `workspace_write`, `exec_build`, `exec_test`, `run_binary`, and image/SVG asset outputs)

**Details:**
1. **Assistant Header (`assistant-header`):**
   - Inline row (`gap: 8pt`):
     - `Petard` (`VIOLET_TEXT`, `13pt` semibold)
     - Model flat tag (`SURFACE_1`, monospace `11pt`, `TEXT_MUTED`)
     - Inline `▶ Thought 2.1s` button (`thought-btn`, transparent at rest, hover `VIOLET_TINT` + `VIOLET_TEXT`). Clicking opens the **Thinking Trace Popup** (or Shift-click / inline toggle if preferred—default popup matching `petard.open_popup("thinking_trace")` with inline expand fallback!).
2. **Collapsible Tool Group (`timeline.rs`):**
   - Borderless `SURFACE_1` card (`r=10`).
   - Summary header (`padding: 8 12`, hover `SURFACE_2`): rotating chevron, `N tool calls`, rose `err-tag` (`K error(s)`) when any step failed, right-aligned total `ms` (tabular).
   - Tool rows (`r=7`, hover `SURFACE_2`):
     - Status dot (`ok` / `err` / pulsing `run` / `idle`)
     - Monospace bold `tool_name` + muted truncated `tool_arg`
     - Right side: inline `Console` flat pill (`SURFACE_2`) on error or console-linked ops (stops event propagation -> jumps straight to `NavId::Console` and flashes `op_id`) + `ms` duration
     - Clicking row expands nested `#0b0d13` (`INSET_BG`, `r=6`, left inset `22pt`) formatted JSON `args` + `output` preview.
3. **Prose & Clickable File Chips (`markdown.rs`):**
   - Upgrade `Inline::Path(path)` from a static label into a **clickable borderless `file-chip`** (`TEAL_TINT` `#0f2326`, `TEAL_TEXT` `#5eead4`, hover `TEAL_TINT_HI` `#143035`, `r=5`, pointing-hand cursor). Clicking emits `StreamDeepLink::OpenFile { path, line }`!
   - Keep `Inline::Code` in `SURFACE_2` (`#171a25`, `#cbd5e1`, `r=5`).
   - Keep `Address`, `OpId`, `ReviewRev` deep links borderless and consistent.
4. **Inline Artifacts & Responsive Grid (`artifacts.rs`):**
   - `ChatArtifact` enum on `ChatMessage` (populated by host from tool results AND synthesized client-side as a fallback from `workspace_patch`/`workspace_write` tool steps when talking to older hosts):
     - `Diff { path, added, removed, preview_lines }` — renders `SURFACE_1` card (`r=10`) with header (`path` + `+N` green / `-M` rose), `#0b0d13` `code-well` (`add` lines tinted `rgba(52,211,153,0.09)` `#a7f3d0`, `del` lines tinted `rgba(251,113,133,0.09)` `#fecdd3`), bottom action bar with `Diff View` (violet pill -> opens Review pane focused on `path`) + `Copy` subtle button.
     - `Image { title, path, format_badge, svg_or_png_bytes }` — renders `SURFACE_1` card with `Generated` tag, `#0b0d13` `image-well` (min-height `126pt`, cached `egui::TextureHandle` rasterized via `resvg` for SVG or `image` crate for PNG/JPEG, subtle ambient illumination for transparent SVGs, bottom-right `SVG · Transparent` badge), bottom action bar with `Open Popup` violet pill.
   - Grid layout: When a turn has >=2 artifacts and `col_w >= 640.0`, lay out in a `1.35fr : 1fr` 2-column grid (`gap: 10pt`); otherwise stack full-width.
5. **Console / Build / Test Result Strip (`artifacts.rs`):**
   - Synthesized from completed `exec_build`, `exec_test`, or `run_binary` steps in the turn (or explicit `console_strips` from host):
     - `SURFACE_1` horizontal bar (`r=10`, `padding: 8 11`), wrapping cleanly on narrow widths.
     - Left: `ok`/`err` dot + monospace label (`exec_build · petard-ui` or `exec_test · petard-ui (14/14)`) + semantic `pass-pill` (`exit=0 · 1.4s` in `GREEN_TINT`/`GREEN_TEXT`, or `exit=101` in `ROSE_TINT`/`ROSE_TEXT`).
     - Right: `⚡ Launch` (`AMBER_TINT`/`AMBER_TEXT`) for build strips, `Console` (`SURFACE_2`) for test/run strips.
6. **Live Burning Flame Status Pill:**
   - Replace the old italic text fallback in `stream.rs` (`if in_progress`) with `flame::paint_live_status_pill(...)`, showing the exact `live_status_line` activity (`Patching settings_modal.rs…`, `Running exec_test…`, `Waiting…`) + tabular elapsed timer.
7. **Assistant Turn Footer (`turn-footer`):**
   - Hover-brightened (`0.72` -> `1.0`), `3×3` dot separators (`#2d3247`):
     - `↩ Reply` button (quotes assistant summary into composer reply bar)
     - `Copy` button (`Copied ✓` 1.3s flash)
     - `· 2 rounds · 12.4s · 19.2k tok` (compact `format_tokens_short`: `<1000` raw, `>=1000` -> `19.2k tok`).

**Verification:**
- Unit tests for artifact extraction from tool steps, compact token formatting (`19200` -> `"19.2k tok"`), grid breakpoint math, and clickable file-chip link emission.

---

### Phase 7 — Creative Flat Composer, 2-Column Slash Palette & Quick IDE Actions

**Goal:** Rebuild the composer dock (`composer.rs`, `popover.rs`, `chips.rs`) to match the 4-row flat obsidian-neon composer while keeping every existing power feature (auto-grow, IME safety, drag-drop files, large-paste chips, `@` mentions, queued follow-ups, mid-turn steer, model/effort scoping).

**Files:**
- `crates/ui/src/chat/composer.rs`
- `crates/ui/src/chat/popover.rs`
- `crates/ui/src/chat/chips.rs`
- `crates/ui/src/chat/queue.rs`
- `crates/ui/src/chat/mod.rs`

**Details:**
1. **Composer Container (`composer-box`):**
   - Borderless `SURFACE_1` (`#11131b`, `r=12`, `padding: 8`, internal vertical `gap: 8`), transitioning smoothly to `COMPOSER_FOCUS_BG` (`#131620`) when focused.
2. **Row 1 — Active Reply Bar (`composer-reply`, conditional):**
   - Rendered inside top of `composer-box` when `composer.reply.is_some()`.
   - Borderless `VIOLET_TINT` (`#1d1833`, `r=8`, `padding: 6 10`): bold `↩ Replying to <who>` + truncated muted quote + `✕` button (also cleared by pressing `Backspace` on empty draft or clicking `✕`).
3. **Row 2 — Context & Command Shelf (`composer-shelf`):**
   - Left (`ctx-group`):
     - Attached chips (`SURFACE_2`, `r=6`, monospace `11pt`, `×` remove; selection chips use `VIOLET_TINT`/`VIOLET_TEXT` with `⌖` prefix).
     - `/ Commands` violet toggle pill (`VIOLET_TINT` / hover `VIOLET_TINT_HI`) — toggles the 2-column Slash Command Palette on click!
   - Right (`btn-row`, hidden/compact below `Medium` tier):
     - `⚡ Rebuild` (`AMBER_TINT`, hover `AMBER_TINT_HI`) -> `ChatAction::RebuildAndLaunch`
     - `Diff` (`SURFACE_2`, hover `SURFACE_3`) -> `ChatAction::OpenDiff { path: None }`
     - `Console` (`SURFACE_2`, hover `SURFACE_3`) -> `ChatAction::OpenConsole { op_id: None }`
4. **Row 3 — Recessed Input Well (`composer-input-well`):**
   - Nested `#0b0d13` (`INSET_BG`, `r=8`, `padding: 9 11`) holding the auto-growing multiline `TextEdit`.
   - Placeholder: `"Ask Petard, type / for instant commands, or @ to attach files/memory…"` (contextually adjusted when busy/not ready).
5. **Row 4 — Bottom Control Bar (`composer-bar`):**
   - Left:
     - Mode pill (`SURFACE_2`, `r=7`, colored dot + `Semantic Step ▾`, borderless popup menu).
     - Model pill (`SURFACE_2`, `r=7`, `gemini-4-neon ▾`, borderless popup menu with custom model input & "this turn only" toggle).
     - **Recessed Segmented Control (`segmented`):** `#0b0d13` (`INSET_BG`, `r=7`, `padding: 2`, `gap: 2`):
       - Borderless segments (`Fast` | `High`, or clicking `High` cycles/opens effort levels `Low`/`Med`/`High`/`Extra High` while `Fast` toggles `SetFast(true)` and `High` toggles `SetFast(false)` + effort!). Active segment uses `VIOLET_TINT` + `VIOLET_TEXT`.
   - Right:
     - Keyboard hint (hidden in `Compact` tier): keycaps in `SURFACE_2` (`r=4`, monospace `10.5pt`) showing `⏎ queue · ⌃⏎ steer` while busy or `⏎ send · ⇧⏎ newline` while idle.
     - Context ring meter (`15×15` painted ring: `#1e2230` track, `#a78bfa` violet under 70%, amber 70–89%, rose >=90% + tabular `4%` readout).
     - Primary button (`30×30`, `r=8`):
       - While busy: `ROSE_TINT` (`#28141c`, hover `ROSE_TINT_HI`) Stop button with `9×9` `ROSE_TEXT` square (+ subtle Queue button when draft has text).
       - While idle: `VIOLET_SOLID` (`#7c4dff`) Send button with crisp white arrow.
6. **2-Column Floating Slash Command Palette (`popover.rs`):**
   - Opens automatically when typing `/` at start of draft OR when toggling `/ Commands`.
   - `SURFACE_2` (`#171a25`, `r=11`, `padding: 8`), full composer width above `composer-box`.
   - Section title: `"FAST PETARD COMMANDS (ZERO-REASONING INSTANT DISPATCH)"` (uppercase `10.5pt` muted).
   - 2-column grid of `SURFACE_1` cards (`r=7`, hover/selected `SURFACE_3`):
     - Instant IDE commands: `/rebuild`, `/diff`, `/console`, `/popup settings`
     - Session/Run commands: `/new`, `/stop`, `/mode semantic|tool|gate`, `/export`, `/clear`, `/help`
     - Plus any enabled Facts slash commands from the project.
   - Full keyboard support (`Up`/`Down`/`Left`/`Right`/`Tab`/`Enter`/`Esc`) without losing composer focus.

**Verification:**
- Unit tests in `composer.rs` and `popover.rs` for 2-column grid keyboard navigation, `/ Commands` toggle button, segmented `Fast`/`High` dispatch, reply bar lifecycle, and responsive `Wide`/`Medium`/`Compact` toolbar non-overlap.

---

### Phase 8 — Cross-IDE Wiring, Native Popups & Flat Toast Feedback (`popups.rs` + `main.rs`)

**Goal:** Wire every single chat button, chip, artifact action, and slash command into real Petard IDE behavior with crisp flat toast feedback.

**Files:**
- `crates/ui/src/chat/popups.rs` *(new)*
- `crates/ui/src/chat/mod.rs`
- `crates/ui/src/main.rs`
- `crates/ui/src/review/pane.rs` (select specific file path when opened via `OpenDiff { path }`)

**Details:**
1. **Expand `ChatAction` & `StreamDeepLink`:**
   - `OpenFile { path: String, line: Option<u32> }` -> opens the borderless **File Viewer Popup** (fetching file content via host `workspace_read` / local workspace path) scrolled to `line`, with line numbers, syntax tinting, and a **"Attach Selection to Chat"** button that pushes a `SelectionAttachment` chip directly into the active composer!
   - `OpenDiff { path: Option<String> }` -> opens/uncollapses the Human Review pane and focuses `path` in `review_view` if present.
   - `OpenConsole { op_id: Option<String> }` -> switches to `NavId::Console` and flashes `op_id` if present.
   - `OpenPopup(ChatPopup)`:
     - `ThinkingTrace { msg_key }` -> borderless modal (`SURFACE_1` shell + `INSET_BG` rounds list) showing all `ThinkingSegment` rounds, durations, and Copy button.
     - `ImagePreview { title, path, format, bytes }` -> borderless lightbox modal with subtle ambient aura / checkerboard toggle, actual dimensions, zoom fit/1:1, and Copy path.
     - `Settings` -> opens `self.settings_modal` directly.
   - `RebuildAndLaunch` -> triggers the project's allowlisted build/launch flow (or sends a host fast-path build/run request / shows clear actionable toast if no build target is configured).
2. **Flat In-Chat Toast (`ide-toast`):**
   - Anchored bottom-right inside the chat well above the composer (`SURFACE_3`, `VIOLET_TEXT`, monospace `11.8pt`, `r=8`, `padding: 8 13`, 2.2s lifetime with fade out) for immediate feedback on chat-scoped commands (`→ petard.open_diff(...)`, `→ clipboard.copy(...)`, `→ agent.focus(...)`), while keeping app-global toasts (Reopen/Undo/Settings) on `PetardApp::show_toast`.

**Verification:**
- Unit tests in `popups.rs` for popup open/Escape-close/backdrop-dismissal and file-line selection extraction.
- Integration tests in `main.rs` verifying every `ChatAction` and `StreamDeepLink` routes cleanly without panics.

---

### Phase 9 — Polish, Regression Testing, DPI & Visual Acceptance

**Goal:** Lock down quality across all window widths, DPI scales, transcript lengths, and edge cases.

**Checklist:**
1. **Automated Rust Verification:**
   - `cargo fmt --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo test -p petard-ui` and `cargo test -p petard-host`
2. **Targeted Regression & Edge-Case Tests:**
   - Long transcripts (>150 messages): viewport culling + semantic turn rail stays 60 fps and jumps accurately to culled off-screen turns.
   - DPI matrix: 100% (`1.0`), 125% (`1.25`), 150% (`1.5`), 200% (`2.0`) — verify semantic rail hit-testing, flame geometry, context ring, and popover coordinates.
   - Window widths: Wide (`1280pt`), Medium (`780pt`), Compact (`420pt`), Minimized (`0pt`) — zero overlapping rects, zero panics (`f32::clamp` guards).
   - Reduced motion (`PETARD_UI_REDUCE_MOTION=1`): static flame, instant jump-to-turn, zero background pulse repaints.
   - Multi-agent safety: confirm Single-Debugger Lease badge and host enforcement remain airtight when switching/spawning/closing tabs.
   - Gate & Reveal continuity: confirm `gate_card.rs` inline mutation approval, `reveal.rs` incremental streaming + Skip, and `queue.rs` queue/steer flows all work seamlessly under the new visual shell.
   - Close guard (`workspace_ui::unsent_work`): accounts for unsent drafts/queues across all open agent tabs.
3. **Human Visual Review:**
   - Run live `petard-ui` against a live or scripted host session with multi-turn diffs, tool errors, passing test strips, generated SVG preview, live burning flame, reply quotes, selection popover, slash palette, and multi-agent tabs; compare side-by-side against `docs/flat-obsidian-neon-chat.html`.

---

## 4. Key Technical Risks & Mitigations

| Risk | Mitigation |
| --- | --- |
| **egui text-selection API limits** (`LabelSelectionState` selection bounds across wrapped paragraphs) | Encapsulate in `selection.rs`; read egui's built-in selection state when available and anchor the popover to pointer-up / selection bounding rect, with fallback copy/reply buttons always accessible on every turn footer. |
| **Animated flame CPU/GPU overhead** | Pre-compute vertex-colored `epaint::Mesh` silhouettes (no per-frame `resvg` rasterization), throttle repaints to `33ms` (~30 Hz), only animate when a live flame is visible, and honor `PETARD_UI_REDUCE_MOTION=1`. |
| **Semantic rail drift under viewport culling (>100 msgs)** | Seed unmeasured turns with `DEFAULT_EST_MSG_H`, update exact `measured_heights` as turns enter viewport, and re-normalize rail offsets incrementally so jumping to a culled turn lands accurately and refines on render. |
| **Host/UI wire compatibility** | Keep every new `ChatMessage` field (`reply_to`, `selections`, `artifacts`, `console_strips`) optional with `#[serde(default)]` and lenient deserializers; gracefully degrade multi-thread tabs on older hosts without `/chat/threads`. |
| **Breaking existing uncommitted UI work (`reveal.rs`, `review/steer.rs`)** | Keep `reveal.rs` untouched in API and hook it directly into the refactored `stream.rs` prose renderer; coordinate any `review/pane.rs` file-focus helper cleanly on top of current `review/` state. |

---

## 5. Recommended Execution Order

For fastest visible momentum and lowest merge risk:

1. **Wave 1 (Visual Foundation + Signature Motion):** Phases **1** (tokens, shell/well split, zero-stroke) -> **2** (burning flame + lightning pill) -> **4** (semantic turn-rail scrollbar).
2. **Wave 2 (Rich Turns + IDE Cards):** Phases **5** (user turn, selection cards, reply quotes, selection popover) -> **6** (assistant header, tool groups, artifact grid, console strips, footer).
3. **Wave 3 (Composer + Multi-Agent + Full Wiring):** Phases **7** (flat composer, 2-col slash palette, quick actions) -> **3** (multi-agent top bar + host thread/worker endpoints) -> **8** (native popups + cross-IDE routing + flat toast) -> **9** (DPI/culling/reduced-motion/regression sweep).
