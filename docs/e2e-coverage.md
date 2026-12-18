# E2E coverage

This is the inventory of what a person can see and do in the desktop app (`petard-ui`), and which end-to-end scenario covers each row (#980). The scenarios are in `crates/ui/tests/e2e/`. They drive the real app headless against an in-process fake host. To run them or add one, see [docs/ci.md](ci.md#ui-scenarios-e2e).

**Status values**

- **covered**: a scenario checks the row and passes.
- **bug**: a scenario checks the row and fails today. The test is `#[ignore = "bug: …"]` until the fix lands.
- **gap**: no scenario yet.

"100% covered" means every row is `covered`. A gap-audit finding adds a row, or changes a row's status. A fix PR adds the scenario that fails first, or extends one, and moves its row to `covered`.

The surfaces and actions below come from the code: the app menu (`menu.rs`), `EntryAction`, `NavId`, the dock tabs (`dock.rs`), `HeaderAction` and `ChatAction`, `ReviewAction`, the transport bar, and the Settings categories. "Every size" means the three window sizes every scenario runs at: 1024×640, 1440×900, and 2560×1440 at scale 2.0.

## Scenarios

| Id | File | What it checks |
|---|---|---|
| S01 | `s01_starts_disconnected.rs` | With nothing at the surface URL, the app opens the start screen and reports the sandbox as offline. The start screen's text is in the AccessKit tree, and no labelled text overlaps. |
| S02 | `s02_thirty_tabs.rs` | With 30 agent tabs (the Coordinator plus 29 spawned agents), the selected tab is on screen and visible tabs do not overlap. Every tab can be reached, with Ctrl+PageDown and with the mouse wheel over the one-row strip (no overflow menu), and is on screen when selected (keyboard focus on a hidden tab, in the header's unit tests); the strip has no `+` (#982). |
| S03 | `s03_long_review_diff.rs` | A 400-line review diff with long lines. The Review dock loads it, and the mouse wheel scrolls to the last line. Expanded and switched to side by side (`U`), Shift+wheel scrolls sideways. No labelled text overlaps. Snapshots are taken at the top and after scrolling. |
| S09 | `s09_context_menu_width.rs` | The agent tab's right-click menu (a region menu) and the title bar's right-click menu (a context menu) are as wide as their rows, not the window or a fixed 400 points, and stay inside the window. A snapshot shows the tab menu open. |
| S10 | `s10_terminal_tabs.rs` | The Terminal with 30 sessions: the session tabs sit in the dock header on one row with no scroll bar (at least three in view at 1440x900), the wheel (vertical, Shift, horizontal) scrolls them, and a session that becomes selected scrolls into view. The status line has Find, Copy and Clear on the right. The settings gear opens the prompt policy in a window that drags by its header, closes with Esc or its X, reopens where it was moved, and saves with one signed request. Snapshots: the panel, the policy window. |

## Window and titlebar

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Titlebar | Sandbox status icon shows offline | S01 (app state); S01 announced | bug: the offline state is an unnamed icon and dot |
| Titlebar | Sandbox status icon opens Settings > Connection | | gap |
| Titlebar | App menu button | | gap |
| Titlebar | Sidebar toggle (workspace) | | gap |
| Titlebar | Back / Forward (Alt+Left / Alt+Right) | | gap |
| Titlebar | Copy project name, copy repo and branch | | gap |
| Titlebar | Live status dot | | gap |
| Titlebar | Settings gear | | gap |
| Titlebar | Review / Context / Terminal dock toggles, unseen-proposal dot | | gap |
| Titlebar | Minimize, maximize, close (close guard) | | gap |
| Titlebar | Right-click menu fits its rows | S09 | covered |
| Window | Every surface at every size without overlap | S01, S02, S03 (labelled text only) | partial |

## App menu

| Surface | Action | Scenario | Status |
|---|---|---|---|
| App menu | New Project (Ctrl+N), disabled while the sandbox is offline | S01 announced | bug: the actions have no AccessKit names |
| App menu | Open Project... (Ctrl+O) | | gap |
| App menu | Open Recent, Clear recents | | gap |
| App menu | Close Project | | gap |
| App menu | Settings, Keyboard Shortcuts | | gap |
| App menu | Exit | | gap |

## Start screen (Entry)

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Entry | Shows when there is no open project | S01 | covered |
| Entry | Recent projects list and empty state | S01 (empty state) | partial |
| Entry | New Project sheet | | gap |
| Entry | Open Project... (folder picker, typed path) | | gap |
| Entry | Clone Repo... (with auth) | | gap |
| Entry | Connect via SSH... | | gap |
| Entry | Connect GitHub... (browse, clone) | | gap |
| Entry | Recent row: open, pin, remove (Undo), copy, show in Explorer | | gap |
| Entry | Missing folder: Locate..., browse | | gap |
| Entry | Open progress, open error (retry, dismiss) | | gap |

## Pages (left rail)

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Rail | Agents, Memory, IR Graph, Facts, Console; collapse at narrow widths | | gap |
| Pages | Ctrl+Tab / Ctrl+Shift+Tab page cycling | | gap (kittest does not call `raw_input_hook`, where the app takes Ctrl+Tab) |
| Memory | Targets, maps, regions, reads, registers, ops, guards | | gap |
| IR Graph | Pan, zoom, fit, select, derived edges | | gap |
| Facts | Items, tools, MCP servers, editor, compiled preview, import | | gap |
| Console | Live log, filter, clear, row menu | | gap |

## Agents page

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Agent tabs | Selected tab is on screen | S02 | covered |
| Agent tabs | Every tab reachable with many tabs (wheel scroll) | S02 | covered |
| Agent tabs | Select a tab (click, Ctrl+PageDown / Ctrl+PageUp) | S02 (keys, clicks) | partial |
| Agent tabs | `+` New Agent tab | | gap |
| Agent tabs | Close, Close others, Close finished, Copy agent id (menu, middle click) | | gap |
| Chat header | New Chat, Export, open the live target | | gap |
| Chat stream | Prompt and response actions (copy, edit and resend, reuse, reply, retry) | | gap |
| Chat stream | Thinking trace, image and file popups | | gap |
| Composer | Type and send, queue, steer, answer a question | | gap |
| Composer | Attach (clipboard image, files, workspace) | | gap |
| Composer | Commands (`/`), model, effort, context window, fast lane, pin | | gap |
| Gate card | Approve gate, reject gate, inspect | | gap |
| Rebuild | Rebuild and launch | | gap |

## Review dock

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Review dock | Opens docked with the latest proposed revision | S03 | covered |
| Review dock | Collapse, expand (Shift+R), reopen, resize | S03 (expand) | partial |
| Diff | Long diff scrolls vertically to the last line | S03 | covered |
| Diff | Side by side scrolls horizontally (Shift+wheel) | S03 | covered; the snapshot shows the code columns empty at the end of the scroll (to audit) |
| Diff | Layout Auto / U / S (`U` cycles) | S03 (`U`) | partial |
| Diff | Scope Cumul / Delta, Source / IR | | gap |
| Diff | Expand folded context | | gap |
| Diff | Line selection, partial accept or discard of a hunk | | gap |
| Change story | Units, J/K/N/P navigation, change checks (X, Space, F), Discard selected, Accept selected | s07_review_discard_selected | partial |
| Revision | Revision picker, delete last revision | | gap |
| Steer bar | Reject (with note, hunk, constraint) | | gap |
| Steer bar | Add constraint, retire constraint (human only) | | gap |
| Steer bar | Snapshot, restore snapshot (human only) | | gap |
| Steer bar | Approve, Force approve, Show full change set (human only) | | gap |
| Export | Export an approved revision, Open folder (human only; the only way out of the review store, #979) | | gap |
| Evidence | Jump to IR node, Console op, Memory op | | gap |

## Dock tabs

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Context tab | Usage, auto-summarize settings, compact | | gap |
| Terminal tab | Session tabs on one row, wheel scroll, selected tab in view | S10 | covered |
| Terminal tab | Prompt policy window (open, drag, close, save) | S10 | covered |
| Terminal tab | Output, find, copy, clear, answer a prompt | | gap |

## Transport bar

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Transport | Step mode (Semantic, Tool, Gate) | | gap |
| Transport | Reset, pause, stop, continue, step, run to end | | gap |
| Transport | Activity feed, latest snapshot | | gap |

## Overlays

| Surface | Action | Scenario | Status |
|---|---|---|---|
| Settings | Connection, Run, Display, Layout, Projects, Shortcuts, About | | gap |
| Command palette | Open, filter, run | | gap |
| Close guard | Ask, stop and close, cancel | | gap |
| Toasts | Notice, Undo, Reopen | | gap |
