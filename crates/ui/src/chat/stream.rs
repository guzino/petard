// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Message stream: asymmetric flat layout (fill-only `#141923` user blocks, flush-canvas
//! assistant prose with syntax-tinted Markdown, thinking disclosure, tool-call timeline,
//! gate-resolution audit pills, copy/reuse actions, viewport culling above 100 messages,
//! and sticky bottom with a `Jump to latest` pill).
//!
//! The `ScrollArea` spans the full page width (scrollbar flush right) and the messages sit
//! in the centered column inside it.

#[path = "markdown.rs"]
pub mod markdown;

use super::artifacts::{self, ArtifactImageCache};
use super::client::{
    is_ready_banner, ChatMessage, ChatReplyQuote, ChatToolStep, GateResolution, ThinkingSegment,
};
use super::layout;
use super::palette;
use super::popups::{self, ActiveTextSelection, SelectionPopoverState};
use super::reveal::{RevealTracker, REVEAL_REPAINT};
use super::timeline::{self, TimelineLink};
use super::turn_rail::{self, TurnRailEntry, TurnRailState, RAIL_COL_W};
use super::working;
use crate::shell;
use crate::theme::Tokens;
use crate::transport::{PauseBoundary, PauseReason, RunSnapshot, RunState, RunSubstate};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, Pos2, Rect, RichText, Sense,
    Stroke, Ui, Vec2,
};
use markdown::DeepLinkToken;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Fill of user messages (Flat Obsidian-Neon `SURFACE_2`, zero stroke).
pub const USER_MSG_BG: Color32 = palette::SURFACE_2;
/// Transcript length above which viewport culling activates to keep long sessions at 60 fps.
pub const CULL_THRESHOLD: usize = 100;
const DEFAULT_EST_MSG_H: f32 = 72.0;
const CULL_OVERSCAN_PX: f32 = 420.0;
const TURN_GAP: f32 = 24.0;
const BOTTOM_PAD: f32 = 26.0;
const USER_MAX_FRAC: f32 = 0.76;
const PILL_H: f32 = 28.0;
const COPY_FLASH: Duration = Duration::from_millis(1400);
/// How long the live turn keeps its height after its content gets shorter (a round collapsing
/// just before the next one opens) before the slack starts to ease out.
const LIVE_FLOOR_HOLD_S: f64 = 0.5;
/// Time constant of the ease that releases lasting slack below the live turn.
const LIVE_FLOOR_EASE_S: f32 = 0.12;

/// Grow-only-for-a-moment height floor of the live assistant turn, keyed by position.
#[derive(Debug, Clone, PartialEq)]
struct LiveTurnFloor {
    key: String,
    h: f32,
    /// When the content first fell below `h` (None while the content fills the floor).
    slack_since: Option<f64>,
    last_t: f64,
}

impl LiveTurnFloor {
    fn new(key: String, h: f32, now: f64) -> Self {
        Self {
            key,
            h,
            slack_since: None,
            last_t: now,
        }
    }

    /// Fold in this frame's natural content height. Growth is taken at once; a dip is held for
    /// [`LIVE_FLOOR_HOLD_S`] and then eased out, so a momentary tall frame (a finished round
    /// drawn in full before it collapses) cannot leave blank space under the turn for the rest
    /// of the stream. Returns true while slack is still being held or released.
    fn update(&mut self, natural: f32, now: f64) -> bool {
        let dt = (now - self.last_t).clamp(0.0, 0.1) as f32;
        self.last_t = now;
        if natural >= self.h - 0.5 {
            self.h = natural;
            self.slack_since = None;
            return false;
        }
        let since = *self.slack_since.get_or_insert(now);
        if now - since >= LIVE_FLOOR_HOLD_S {
            let slack = (self.h - natural) * (-dt / LIVE_FLOOR_EASE_S).exp();
            self.h = if slack < 0.5 {
                natural
            } else {
                natural + slack
            };
        }
        true
    }
}

/// Deep link clicked inside markdown prose, a tool-call timeline row, or a gate audit pill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDeepLink {
    MemoryAddr { raw: String, addr: u64 },
    ConsoleOp { op_id: String, tool: String },
    ReviewRev(u32),
    FilePath { path: String, line: Option<usize> },
}

/// The stream link a clicked markdown chip asks for.
fn stream_link(tok: DeepLinkToken) -> StreamDeepLink {
    match tok {
        DeepLinkToken::Address { raw, addr } => StreamDeepLink::MemoryAddr { raw, addr },
        DeepLinkToken::OpId(op_id) => StreamDeepLink::ConsoleOp {
            op_id,
            tool: String::new(),
        },
        DeepLinkToken::ReviewRev { rev, .. } => StreamDeepLink::ReviewRev(rev),
        DeepLinkToken::FilePath { path, line } => StreamDeepLink::FilePath { path, line },
    }
}

/// Extra Flat Obsidian-Neon actions emitted from stream turns (artifacts, reply, popups).
#[derive(Debug, Clone, PartialEq)]
pub enum StreamAction {
    ReplyTo(ChatReplyQuote),
    /// A file or image sent with a user message was clicked.
    OpenAttachment(super::client::ChatAttachmentMeta),
    /// Switch the Agents page to a spawned agent's own chat tab.
    OpenAgentTab(String),
    OpenDiff(Option<String>),
    OpenImagePopup {
        title: String,
        path: String,
    },
    OpenThinkingPopup {
        title: String,
        model: String,
        segments: Vec<ThinkingSegment>,
        segment_titles: Vec<String>,
        total_ms: u64,
    },
    RebuildAndLaunch,
    /// The run waits on a terminal prompt: show the dock's Terminal tab (#982).
    OpenTerminal,
    Toast(String),
    /// Retry or edit-and-resend (#269): send `message` (the prompt as written when `None`)
    /// in place of the prompt `rewind_to`, dropping it and everything after it.
    Resend {
        rewind_to: u64,
        message: Option<String>,
    },
    /// The person answered the agent's open question (`ask_user`, #166).
    AnswerQuestion {
        call_id: String,
        answers: serde_json::Value,
    },
}

/// A sent prompt being edited in place before it goes out again (#269).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PromptEdit {
    pub id: u64,
    pub draft: String,
    /// The edit field's id once drawn; focus moves there on the first frame.
    edit_id: Option<egui::Id>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecisionTone {
    Approved,
    Rejected,
    Other,
}

/// Where a background file scan leaves its index.
type FileIndexSlot = std::sync::Arc<std::sync::Mutex<Option<markdown::WorkspaceFileIndex>>>;

#[derive(Debug, Clone)]
pub struct StreamState {
    /// True while the view follows new output.
    pub pin_to_bottom: bool,
    /// Height floor for the live assistant turn while it streams or reveals, so partial markdown
    /// or round hand-offs cannot make the transcript jump. Brief dips are held; lasting slack
    /// eases out (see [`LiveTurnFloor::update`]). Cleared once the turn is settled.
    live_turn_floor: Option<LiveTurnFloor>,
    /// Scroll to the end on the next frame (pill click or a fresh send).
    pub jump_requested: bool,
    /// Message count when the user scrolled away, to tell "new output" from plain history.
    pub len_when_unpinned: usize,
    /// Vertical scroll offset seen last frame.
    pub last_offset: f32,
    /// Viewport and content heights seen last frame.
    pub last_viewport_h: f32,
    pub last_content_h: f32,
    /// Index range of messages actually rendered on the most recent frame (useful for culling).
    pub last_rendered_range: Range<usize>,
    /// Cached per-message rendered heights (including leading gap) for viewport culling.
    measured_heights: HashMap<String, f32>,
    /// Expanded thinking disclosure keys (`think:<msg_key>`).
    pub expanded_thinking: HashSet<String>,
    /// Auto-collapse state for per-round explanations (collapses prior round on new arrival).
    pub round_collapse: timeline::RoundCollapseState,
    /// Expanded tool-group disclosure keys (`tools:<msg_key>`).
    pub expanded_groups: HashSet<String>,
    /// Expanded individual tool-step keys (`step:<msg_key>:<call_id>`).
    pub expanded_steps: HashSet<String>,
    /// Expanded long code-block keys (`code:<msg_key>:<block_idx>`).
    pub expanded_code: HashSet<String>,
    /// Expanded delegated worker cards (`deleg:<msg_key>:<agent_id>`).
    pub expanded_delegations: HashSet<String>,
    /// Picks on the agent's open question cards, by call id (#166).
    pub ask_drafts: HashMap<String, super::ask::AskDraft>,
    /// Live worker summaries for the currently running turn.
    pub live_agents: Vec<crate::transport::AgentRunSummary>,
    /// Most recent copy-button flash (`(key, when)`).
    pub copied_feedback: Option<(String, Instant)>,
    /// Start instant while `RunSubstate::WaitingModel` is active, for live `"Thinking Ns"`.
    pub waiting_model_since: Option<Instant>,
    /// Host run state for the active turn's status line; `None` when the host is unknown.
    pub live_run: Option<LiveRun>,
    /// True while this turn is still running. A tool-less closer then stays in progress.
    pub turn_continuing: bool,
    /// The running tool step (`id` or name) and when the stream first saw it running.
    running_step: Option<(String, Instant)>,
    /// User message text queued for composer reuse when the user clicks `Reuse`.
    pending_reuse: Option<String>,
    /// Deep links clicked during the current frame, drained by `main.rs`.
    pending_links: Vec<StreamDeepLink>,
    /// Links middle-clicked to open in the background: their page is queued, not shown.
    background_links: Vec<StreamDeepLink>,
    /// Extra UI actions (Reply, Diff View, Image Popup, Thinking Popup, Launch, Toast).
    pending_actions: Vec<StreamAction>,
    /// Incremental reveal tracker for newly arriving assistant text responses.
    pub reveal: RevealTracker,
    /// Semantic Turn-Rail scrollbar state & violet turn-flash timer.
    pub rail: TurnRailState,
    /// One-shot vertical scroll offset target (from Turn Rail click/drag or Reply tag jump).
    pending_scroll_y: Option<f32>,
    /// Workspace root for resolving SVG/image artifact previews and verified file tags.
    pub workspace_root: Option<PathBuf>,
    /// Cached workspace file & git-ref index (`(root, last_scan, index)`).
    file_index_cache: Option<(PathBuf, Instant, markdown::WorkspaceFileIndex)>,
    /// A rescan running off the UI thread: the root it scans and where it leaves the index.
    file_index_scan: Option<(PathBuf, FileIndexSlot)>,
    /// Cached GPU textures for inline image/SVG artifacts.
    pub image_cache: ArtifactImageCache,
    /// Floating text-selection popover state (`↩ Reply` / `Copy`).
    pub selection_popover: SelectionPopoverState,
    /// Active model name fallback shown on assistant headers when `msg.model` is absent.
    pub active_model_label: String,
    /// Find in this transcript (Ctrl+F, #273).
    pub find: super::find::FindState,
    /// Middle-click autoscroll is driving the transcript (it turns stick-to-bottom off).
    pub autoscrolling: bool,
    /// Retry and Edit may send now (#269): the primary thread, idle, with a ready model.
    pub rewind_ready: bool,
    /// Id of the newest review feedback in the thread (0 when none): prompts at or before
    /// it cannot be retried or edited, since that would cut the human's review record.
    pub rewind_floor: u64,
    /// The prompt being edited in place, if any.
    pub editing: Option<PromptEdit>,
    /// `(response id, prompt id)` of the turn Retry runs again this frame.
    retry_for: Option<(u64, u64)>,
}

impl Default for StreamState {
    fn default() -> Self {
        Self {
            pin_to_bottom: true,
            jump_requested: false,
            len_when_unpinned: 0,
            last_offset: 0.0,
            last_viewport_h: 0.0,
            last_content_h: 0.0,
            last_rendered_range: 0..0,
            measured_heights: HashMap::new(),
            expanded_thinking: HashSet::new(),
            round_collapse: timeline::RoundCollapseState::default(),
            expanded_groups: HashSet::new(),
            expanded_steps: HashSet::new(),
            expanded_code: HashSet::new(),
            expanded_delegations: HashSet::new(),
            ask_drafts: HashMap::new(),
            live_agents: Vec::new(),
            copied_feedback: None,
            waiting_model_since: None,
            live_run: None,
            turn_continuing: false,
            running_step: None,
            pending_reuse: None,
            pending_links: Vec::new(),
            background_links: Vec::new(),
            pending_actions: Vec::new(),
            reveal: RevealTracker::default(),
            rail: TurnRailState::default(),
            pending_scroll_y: None,
            workspace_root: None,
            file_index_cache: None,
            file_index_scan: None,
            live_turn_floor: None,
            image_cache: ArtifactImageCache::default(),
            selection_popover: SelectionPopoverState::default(),
            active_model_label: String::new(),
            rewind_ready: false,
            rewind_floor: 0,
            editing: None,
            retry_for: None,
            find: super::find::FindState::default(),
            autoscrolling: false,
        }
    }
}

impl StreamState {
    pub fn request_jump(&mut self) {
        self.jump_requested = true;
        self.pin_to_bottom = true;
    }

    /// Updates the workspace root used to resolve artifact images, file viewer paths, and
    /// verified inline file chips. Resets the cached file index when the root changes.
    pub fn sync_workspace_root(&mut self, root: Option<PathBuf>) {
        if self.workspace_root != root {
            self.workspace_root = root;
            self.file_index_cache = None;
        }
    }

    /// The cached workspace file index, if one was built (see [`Self::refresh_file_index`]).
    #[cfg(test)]
    pub fn file_index(&self) -> Option<&markdown::WorkspaceFileIndex> {
        self.file_index_cache.as_ref().map(|(_, _, idx)| idx)
    }

    /// Keeps the cached workspace file index current: when it is absent, for another root, or
    /// older than 5 s, the tree is rescanned on a background thread (a large project takes
    /// hundreds of ms to walk) while the previous index stays in use. A finished scan is
    /// taken here on a later frame; `ctx` is repainted when it is ready.
    pub fn refresh_file_index(&mut self, ctx: &egui::Context) {
        const FILE_INDEX_TTL: Duration = Duration::from_secs(5);
        let Some(root) = self.workspace_root.clone() else {
            self.file_index_cache = None;
            self.file_index_scan = None;
            return;
        };
        if let Some((scan_root, slot)) = &self.file_index_scan {
            let done = slot.lock().ok().and_then(|mut s| s.take());
            if let Some(idx) = done {
                if *scan_root == root {
                    self.file_index_cache = Some((root.clone(), Instant::now(), idx));
                }
                self.file_index_scan = None;
            } else if *scan_root != root {
                // The project changed under a running scan: its result is not wanted.
                self.file_index_scan = None;
            }
        }
        let fresh = self
            .file_index_cache
            .as_ref()
            .is_some_and(|(cached_root, at, _)| {
                *cached_root == root && at.elapsed() < FILE_INDEX_TTL
            });
        if !fresh && self.file_index_scan.is_none() {
            let slot = FileIndexSlot::default();
            let (scan_root, out, ctx) = (root.clone(), slot.clone(), ctx.clone());
            std::thread::spawn(move || {
                let idx = markdown::WorkspaceFileIndex::scan(&scan_root);
                if let Ok(mut s) = out.lock() {
                    *s = Some(idx);
                }
                ctx.request_repaint();
            });
            self.file_index_scan = Some((root, slot));
        }
    }

    /// Updates pinning from the scroll view's last geometry.
    pub fn observe(&mut self, offset_y: f32, viewport_h: f32, content_h: f32, msg_count: usize) {
        self.last_offset = offset_y;
        self.last_viewport_h = viewport_h;
        self.last_content_h = content_h;
        let at_bottom = layout::is_at_bottom(offset_y, viewport_h, content_h);
        if self.pin_to_bottom && !at_bottom {
            self.len_when_unpinned = msg_count;
        }
        self.pin_to_bottom = at_bottom;
    }

    /// Offset that shows the end of last frame's content.
    pub fn max_offset(&self) -> f32 {
        (self.last_content_h - self.last_viewport_h).max(0.0)
    }

    pub fn has_new_output(&self, msg_count: usize) -> bool {
        !self.pin_to_bottom && msg_count > self.len_when_unpinned
    }

    /// Syncs the live `"Thinking Ns"` timer with `RunSubstate::WaitingModel`.
    pub fn sync_waiting_model(&mut self, waiting: bool) {
        match (waiting, self.waiting_model_since.is_some()) {
            (true, false) => self.waiting_model_since = Some(Instant::now()),
            (false, true) => self.waiting_model_since = None,
            _ => {}
        }
    }

    /// Copies what the active turn's status line needs from the latest run snapshot.
    pub fn sync_live_run(&mut self, run: Option<&RunSnapshot>) {
        self.live_run = run.map(|r| LiveRun {
            state: r.state,
            substate: r.substate,
            used: r.rounds.used,
            budget: r.rounds.budget,
            nudge: r.rounds.nudge,
            pause: r
                .pause
                .as_ref()
                .filter(|_| matches!(r.state, RunState::Paused | RunState::Pausing))
                .map(|p| LivePause {
                    reason: p.reason,
                    boundary: p.boundary,
                    tool: p.tool.clone().filter(|s| !s.is_empty()),
                    target: p
                        .memory_preview
                        .as_ref()
                        .map(|m| {
                            let addr = if m.addr_hex.is_empty() {
                                format!("0x{:x}", m.addr)
                            } else {
                                m.addr_hex.clone()
                            };
                            format!("{addr} +{} B", m.len)
                        })
                        .or_else(|| {
                            Some(p.summary.split_whitespace().collect::<Vec<_>>().join(" "))
                                .filter(|s| !s.is_empty())
                        }),
                }),
        });
    }

    pub fn take_pending_reuse(&mut self) -> Option<String> {
        self.pending_reuse.take()
    }

    pub fn take_pending_links(&mut self) -> Vec<StreamDeepLink> {
        std::mem::take(&mut self.pending_links)
    }

    /// Links middle-clicked this frame (see [`StreamState::take_pending_links`]).
    pub fn take_background_links(&mut self) -> Vec<StreamDeepLink> {
        std::mem::take(&mut self.background_links)
    }

    pub fn push_deep_link(&mut self, link: StreamDeepLink) {
        self.pending_links.push(link);
    }

    /// Moves `other`'s queued actions and links here, so a secondary stream (a spawned
    /// agent's chat) is handled by the same drain as the primary one.
    pub fn absorb_pending(&mut self, other: &mut StreamState) {
        self.pending_actions.append(&mut other.pending_actions);
        self.pending_links.append(&mut other.pending_links);
        self.background_links.append(&mut other.background_links);
    }

    pub fn take_pending_actions(&mut self) -> Vec<StreamAction> {
        std::mem::take(&mut self.pending_actions)
    }

    /// Queues `action` as if the stream had raised it (page tests).
    #[cfg(test)]
    pub(crate) fn push_action(&mut self, action: StreamAction) {
        self.pending_actions.push(action);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct StreamGeom {
    pub col_w: f32,
    #[allow(dead_code)]
    pub side_pad: f32,
}

/// Computes the contiguous message index range overlapping the visible scroll window plus
/// `overscan_px` above and below, returning `(range, top_spacer_px, bottom_spacer_px)`.
pub fn compute_cull_window(
    heights: &[f32],
    scroll_y: f32,
    viewport_h: f32,
    overscan_px: f32,
) -> (Range<usize>, f32, f32) {
    if heights.is_empty() {
        return (0..0, 0.0, 0.0);
    }
    let vp_h = viewport_h.max(200.0);
    let min_y = (scroll_y - overscan_px).max(0.0);
    let max_y = scroll_y + vp_h + overscan_px;

    let mut y = 0.0_f32;
    let mut start = heights.len();
    let mut end = 0usize;
    let mut top_spacer = 0.0_f32;
    let mut bottom_spacer = 0.0_f32;

    for (idx, &h) in heights.iter().enumerate() {
        let item_top = y;
        let item_bot = y + h.max(1.0);
        if item_bot < min_y {
            top_spacer += h.max(1.0);
        } else if item_top <= max_y {
            if start == heights.len() {
                start = idx;
            }
            end = idx + 1;
        } else {
            bottom_spacer += h.max(1.0);
        }
        y = item_bot;
    }

    if start >= end {
        // Fallback: anchor to the last message so the viewport is never blank.
        let last = heights.len() - 1;
        let top: f32 = heights[..last].iter().map(|h| h.max(1.0)).sum();
        return (last..heights.len(), top, 0.0);
    }

    (start..end, top_spacer, bottom_spacer)
}

/// Comfortable top inner padding above the first message at rest inside the workspace island.
const FIRST_MSG_TOP_PAD: f32 = 24.0;
/// Height of the top-edge gradient fade scrim dissolving scrolled messages into `WELL_BG`.
pub const TOP_FADE_H: f32 = 32.0;
/// Height of the subtle top elevation shadow cue paired with the fade scrim when scrolled.
const TOP_SHADOW_H: f32 = 12.0;
/// Horizontal clearance on the right so the fade scrim stays clear of egui's vertical scrollbar
/// when the right-hand Semantic Turn Rail is hidden.
const SCROLLBAR_CLEARANCE: f32 = 14.0;
/// Left inset keeping the opaque top of the scrim off the island's rounded top-left corner
/// (the right edge already clears the top-right corner via the rail or `SCROLLBAR_CLEARANCE`).
const SCRIM_CORNER_INSET: f32 = palette::R_ISLAND.nw as f32;
/// How far the scroll scrims reach past the text column on each side (the turn-flash outset), so
/// they cover the transcript blocks without painting a band across the empty gutters.
const SCRIM_COLUMN_MARGIN: f32 = 8.0;

/// Horizontal span of a scroll scrim: the text `column` plus [`SCRIM_COLUMN_MARGIN`], kept off the
/// island's rounded corner and clear of the scrollbar. `None` when too narrow to paint.
fn scrim_x_span(viewport_rect: Rect, column: egui::Rangef, show_rail: bool) -> Option<(f32, f32)> {
    let left = (viewport_rect.left() + SCRIM_CORNER_INSET).max(column.min - SCRIM_COLUMN_MARGIN);
    let right = if show_rail {
        viewport_rect.right()
    } else {
        viewport_rect.right() - SCROLLBAR_CLEARANCE
    }
    .min(column.max + SCRIM_COLUMN_MARGIN);
    (right > left + 2.0).then_some((left, right))
}

/// Paints a pointer-event-transparent vertical gradient fade scrim (`WELL_BG` 100% -> 0%) and
/// subtle top elevation shadow across the top `TOP_FADE_H` px of the chat scroll viewport when
/// scrolled (`scroll_offset_y > 0.5`). Leaves the scrollbar clear and does nothing at rest.
pub fn paint_top_scroll_scrim(
    painter: &egui::Painter,
    viewport_rect: Rect,
    column: egui::Rangef,
    show_rail: bool,
    scroll_offset_y: f32,
) {
    use eframe::egui::epaint::{Mesh, Vertex, WHITE_UV};

    if scroll_offset_y <= 0.5 || viewport_rect.width() <= 4.0 || viewport_rect.height() < 16.0 {
        return;
    }
    let Some((left, scrim_right)) = scrim_x_span(viewport_rect, column, show_rail) else {
        return;
    };

    let scrim_t = (scroll_offset_y / 14.0).clamp(0.0, 1.0);
    let shadow_t = (scroll_offset_y / 24.0).clamp(0.0, 1.0);
    let fade_h = TOP_FADE_H.min(viewport_rect.height());
    let top = viewport_rect.top();

    // 1. Multi-stop smooth ease-out gradient transitioning from 100% `WELL_BG` down to 0%.
    const BANDS: usize = 8;
    let bg = palette::WELL_BG;
    let mut fade_mesh = Mesh::default();
    for i in 0..=BANDS {
        let frac = i as f32 / BANDS as f32;
        let y = top + fade_h * frac;
        let ease = (1.0 - frac).powf(1.85);
        let alpha = (255.0 * scrim_t * ease).round().clamp(0.0, 255.0) as u8;
        let col = Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), alpha);
        fade_mesh.vertices.push(Vertex {
            pos: Pos2::new(left, y),
            uv: WHITE_UV,
            color: col,
        });
        fade_mesh.vertices.push(Vertex {
            pos: Pos2::new(scrim_right, y),
            uv: WHITE_UV,
            color: col,
        });
    }
    for i in 0..BANDS as u32 {
        let row = i * 2;
        fade_mesh
            .indices
            .extend_from_slice(&[row, row + 1, row + 2, row + 1, row + 3, row + 2]);
    }
    painter.add(egui::Shape::mesh(fade_mesh));

    // 2. Subtle top elevation shadow cue fading in smoothly when scrolled (`scroll_offset > 0`).
    let shadow_h = TOP_SHADOW_H.min(fade_h);
    let shadow_top_alpha = (68.0 * shadow_t).round().clamp(0.0, 255.0) as u8;
    if shadow_top_alpha > 0 {
        let mut shadow_mesh = Mesh::default();
        const SHADOW_BANDS: usize = 4;
        for i in 0..=SHADOW_BANDS {
            let frac = i as f32 / SHADOW_BANDS as f32;
            let y = top + shadow_h * frac;
            let a = (shadow_top_alpha as f32 * (1.0 - frac).powi(2))
                .round()
                .clamp(0.0, 255.0) as u8;
            let col = Color32::from_rgba_unmultiplied(0, 0, 0, a);
            shadow_mesh.vertices.push(Vertex {
                pos: Pos2::new(left, y),
                uv: WHITE_UV,
                color: col,
            });
            shadow_mesh.vertices.push(Vertex {
                pos: Pos2::new(scrim_right, y),
                uv: WHITE_UV,
                color: col,
            });
        }
        for i in 0..SHADOW_BANDS as u32 {
            let row = i * 2;
            shadow_mesh.indices.extend_from_slice(&[
                row,
                row + 1,
                row + 2,
                row + 1,
                row + 3,
                row + 2,
            ]);
        }
        painter.add(egui::Shape::mesh(shadow_mesh));
    }
}

/// Mirror of [`paint_top_scroll_scrim`] for the bottom edge, just above the composer: fades
/// `WELL_BG` from opaque at the bottom to clear over `TOP_FADE_H`, with a soft upward shadow,
/// whenever there is more transcript below (`below_px > 0.5`). Nothing is painted when the view
/// sits at the newest message.
pub fn paint_bottom_scroll_scrim(
    painter: &egui::Painter,
    viewport_rect: Rect,
    column: egui::Rangef,
    show_rail: bool,
    below_px: f32,
) {
    use eframe::egui::epaint::{Mesh, Vertex, WHITE_UV};

    if below_px <= 0.5 || viewport_rect.width() <= 4.0 || viewport_rect.height() < 16.0 {
        return;
    }
    let Some((left, right)) = scrim_x_span(viewport_rect, column, show_rail) else {
        return;
    };
    let scrim_t = (below_px / 14.0).clamp(0.0, 1.0);
    let shadow_t = (below_px / 24.0).clamp(0.0, 1.0);
    let fade_h = TOP_FADE_H.min(viewport_rect.height());
    let bottom = viewport_rect.bottom();

    let band =
        |painter: &egui::Painter, h: f32, bands: usize, rgb: Color32, peak: f32, pow: f32| {
            let mut mesh = Mesh::default();
            for i in 0..=bands {
                let frac = i as f32 / bands as f32;
                let y = bottom - h * frac;
                let a = (peak * (1.0 - frac).powf(pow)).round().clamp(0.0, 255.0) as u8;
                let col = Color32::from_rgba_unmultiplied(rgb.r(), rgb.g(), rgb.b(), a);
                mesh.vertices.push(Vertex {
                    pos: Pos2::new(left, y),
                    uv: WHITE_UV,
                    color: col,
                });
                mesh.vertices.push(Vertex {
                    pos: Pos2::new(right, y),
                    uv: WHITE_UV,
                    color: col,
                });
            }
            for i in 0..bands as u32 {
                let row = i * 2;
                mesh.indices
                    .extend_from_slice(&[row, row + 1, row + 2, row + 1, row + 3, row + 2]);
            }
            painter.add(egui::Shape::mesh(mesh));
        };
    // 1. `WELL_BG` fade (opaque at the bottom edge, clear at the top of the band).
    band(painter, fade_h, 8, palette::WELL_BG, 255.0 * scrim_t, 1.85);
    // 2. Soft upward elevation shadow right at the edge.
    let shadow_peak = 68.0 * shadow_t;
    if shadow_peak >= 1.0 {
        band(
            painter,
            TOP_SHADOW_H.min(fade_h),
            4,
            Color32::BLACK,
            shadow_peak,
            2.0,
        );
    }
}

/// Lays one transcript turn out in a child exactly `width` wide and reserves `width` x
/// `max(content, min_h)` in `ui`. Reserving the fixed width (rather than the child's `min_rect`)
/// keeps an over-wide widget inside (a long unbreakable token) from widening the transcript
/// column: egui grows a parent's `max_rect` to fit any overflow, and every later block that sizes
/// itself from `available_width()` would then run past the composer. Overflow is clipped just
/// outside the column. Returns the content height.
fn column_block(ui: &mut Ui, width: f32, min_h: f32, add: impl FnOnce(&mut Ui)) -> f32 {
    let origin = ui.cursor().min;
    let avail_h = ui.available_rect_before_wrap().height().max(0.0);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(origin, Vec2::new(width, avail_h)))
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    let clip = ui.clip_rect();
    let clip_l = (origin.x - SCRIM_COLUMN_MARGIN).max(clip.left());
    let clip_r = (origin.x + width + SCRIM_COLUMN_MARGIN).min(clip.right());
    if clip_r > clip_l {
        child.set_clip_rect(Rect::from_x_y_ranges(clip_l..=clip_r, clip.y_range()));
    }
    add(&mut child);
    let content_h = (child.min_rect().bottom() - origin.y).max(0.0);
    ui.advance_cursor_after_rect(Rect::from_min_size(
        origin,
        Vec2::new(width, content_h.max(min_h)),
    ));
    content_h
}

pub fn show(
    ui: &mut Ui,
    t: &Tokens,
    session_id: &str,
    messages: &[ChatMessage],
    geom: StreamGeom,
    state: &mut StreamState,
) {
    // Enable native text selection inside chat messages for the floating selection popover.
    ui.style_mut().interaction.selectable_labels = true;

    let stage_rect = ui.available_rect_before_wrap();
    let show_rail =
        stage_rect.width() >= 220.0 && stage_rect.height() >= 80.0 && !messages.is_empty();
    let rail_w = if show_rail { RAIL_COL_W } else { 0.0 };
    let (scroll_rect, rail_rect) = if !show_rail {
        (stage_rect, Rect::NOTHING)
    } else {
        let s_rect = Rect::from_min_max(
            stage_rect.min,
            Pos2::new(
                (stage_rect.right() - rail_w).max(stage_rect.left() + 40.0),
                stage_rect.bottom(),
            ),
        );
        let r_rect =
            Rect::from_min_max(Pos2::new(s_rect.right(), stage_rect.top()), stage_rect.max);
        (s_rect, r_rect)
    };

    // Find (#273): Ctrl+F opens the bar; typing jumps to the first match; the renderers
    // highlight the term while this transcript draws.
    if !crate::shortcuts::is_modal_open(ui.ctx())
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
    {
        state.find.open = true;
        state.find.focus = true;
    }
    let find_hits = state
        .find
        .term()
        .map(|q| super::find::matches(messages, q))
        .unwrap_or_default();
    let find_query = state.find.term().unwrap_or("").to_lowercase();
    let mut find_goto = false;
    if state.find.seen.0 != find_query {
        state.find.current = 0;
        find_goto = !find_hits.is_empty();
    } else if state.find.current >= find_hits.len() {
        state.find.current = 0;
    }
    state.find.seen = (find_query, messages.len());
    super::find::set_term(ui.ctx(), state.find.term());

    // Transcript keys (#271), read before the composer draws so it never sees them.
    let turn_step = match transcript_key(ui.ctx()) {
        Some(TranscriptKey::Turn(dir)) => Some(dir),
        Some(k) => {
            apply_transcript_key(state, k);
            None
        }
        None => None,
    };

    let jump = std::mem::take(&mut state.jump_requested);
    let explicit_scroll = state.pending_scroll_y.take();
    let mut area = egui::ScrollArea::vertical()
        .id_salt(("agents_chat_log", session_id))
        .auto_shrink([false, false])
        .scroll_bar_visibility(if show_rail {
            egui::scroll_area::ScrollBarVisibility::AlwaysHidden
        } else {
            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded
        })
        // Middle-click autoscroll moves the offset itself: sticking would snap it back.
        .stick_to_bottom(explicit_scroll.is_none() && !state.rail.dragging && !state.autoscrolling);
    if let Some(target_y) = explicit_scroll {
        area = area.vertical_scroll_offset(target_y.max(0.0));
        state.pin_to_bottom = false;
    } else if jump {
        // Jump without animation to last frame's end: an animated scroll reads back as
        // "not at bottom" and unpins again, and egui does not clamp an oversized offset.
        area = area.vertical_scroll_offset(state.max_offset());
    }
    let last_assistant_idx = messages
        .iter()
        .rposition(|m| m.role != "user" && m.role != "system");
    state.rewind_floor = rewind_floor(messages);
    state.retry_for = retry_target(messages).filter(|_| state.rewind_ready);
    let floor = state.rewind_floor;
    if state.editing.as_ref().is_some_and(|e| {
        !state.rewind_ready
            || !messages
                .iter()
                .any(|m| m.id == e.id && m.id > floor && is_rewindable(m))
    }) {
        // A turn started, or the prompt left the thread: nothing left to edit.
        state.editing = None;
    }

    let reduce_motion = crate::motion::reduce_motion();
    let now = Instant::now();
    state.reveal.prepare_frame(
        session_id,
        messages.iter().enumerate().filter_map(|(i, m)| {
            if is_ready_banner(m) {
                return None;
            }
            let is_asst = m.role != "user" && m.role != "system";
            let last = Some(i) == last_assistant_idx;
            let open_promise = last && state.turn_continuing && is_open_promise(m);
            let in_progress = m.is_placeholder() || open_promise || m.is_steer_segment();
            Some((msg_key(i, m), is_asst, in_progress, m.text.as_str()))
        }),
        now,
        reduce_motion,
    );

    // Sync auto-collapse + interactive word-chunk reveal for per-round explanations.
    state.refresh_file_index(ui.ctx());
    state.round_collapse.sync_session(session_id);
    let mut round_reveal_items: Vec<(String, bool, String)> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        if is_ready_banner(m) || m.role == "user" || m.role == "system" {
            continue;
        }
        let rounds = timeline::collect_round_explanations(m);
        let key = msg_key(i, m);
        let last = Some(i) == last_assistant_idx;
        let open_promise = last && state.turn_continuing && is_open_promise(m);
        let in_progress = m.is_placeholder() || open_promise;
        let has_final = !in_progress && !m.is_steer_segment() && !m.text.trim().is_empty();
        let active_round =
            state
                .round_collapse
                .sync_message(&key, rounds.len(), in_progress, has_final);
        for (r_idx, item) in rounds.iter().enumerate() {
            round_reveal_items.push((
                timeline::round_reveal_key(&key, r_idx),
                active_round == Some(r_idx),
                item.text.clone(),
            ));
        }
    }
    state.reveal.prepare_rounds(
        session_id,
        round_reveal_items
            .iter()
            .map(|(k, active, text)| (k.clone(), *active, text.as_str())),
        now,
        reduce_motion,
    );
    if state.reveal.has_active() {
        ui.ctx()
            .request_repaint_after(super::reveal::REVEAL_REPAINT);
    }

    // Build proportional Turn Rail metadata from measured/estimated turn heights.
    let mut rail_entries: Vec<TurnRailEntry> = Vec::new();
    {
        let mut cursor_y = 0.0_f32;
        let mut turn_num = 0usize;
        for (i, m) in messages.iter().enumerate() {
            if is_ready_banner(m) {
                continue;
            }
            let h = state
                .measured_heights
                .get(&msg_key(i, m))
                .copied()
                .unwrap_or(DEFAULT_EST_MSG_H + TURN_GAP)
                .max(16.0);
            if m.role != "system" {
                turn_num += 1;
                let is_user = m.role == "user";
                let last = Some(i) == last_assistant_idx;
                let open_promise = last && state.turn_continuing && is_open_promise(m);
                let is_live = !is_user
                    && last
                    && (m.is_placeholder() || open_promise || state.waiting_model_since.is_some());
                let diff_stats = if is_user {
                    None
                } else {
                    artifacts::turn_diff_stats(&m.tool_steps)
                };
                let has_error = !is_user
                    && m.tool_steps
                        .iter()
                        .any(|s| s.status.as_deref() == Some("error"));
                let has_pass = !is_user && artifacts::turn_has_passing_strip(&m.tool_steps);
                let snippet = if m.text.trim().is_empty() && is_live {
                    "Working…".to_string()
                } else if is_user {
                    m.text.trim().to_string()
                } else {
                    markdown::plain_snippet(&m.text)
                };
                rail_entries.push(TurnRailEntry {
                    msg_idx: i,
                    turn_num,
                    is_user,
                    y_start: cursor_y,
                    height: h,
                    snippet,
                    has_diff: diff_stats.is_some(),
                    diff_stats,
                    has_error,
                    has_pass,
                    is_live,
                });
            }
            cursor_y += h;
        }
    }

    let (render_range, top_spacer, bottom_spacer) = if messages.len() > CULL_THRESHOLD {
        let est_heights: Vec<f32> = messages
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let key = msg_key(i, m);
                state
                    .measured_heights
                    .get(&key)
                    .copied()
                    .unwrap_or(DEFAULT_EST_MSG_H + TURN_GAP)
            })
            .collect();
        let total_est: f32 = est_heights.iter().sum();
        let vp_h = if state.last_viewport_h > 1.0 {
            state.last_viewport_h
        } else {
            scroll_rect.height().max(240.0)
        };
        let scroll_y = if state.pin_to_bottom || jump {
            (total_est - vp_h).max(0.0)
        } else {
            state.last_offset
        };
        compute_cull_window(&est_heights, scroll_y, vp_h, CULL_OVERSCAN_PX)
    } else {
        (0..messages.len(), 0.0, 0.0)
    };
    state.last_rendered_range = render_range.clone();

    let inner_col_w = geom.col_w.min((scroll_rect.width() - 16.0).max(80.0));
    let max_side_pad = (scroll_rect.width() - inner_col_w).max(0.0);
    let inner_side_pad = geom.side_pad.clamp(0.0, max_side_pad);

    let prev_offset_y = state.last_offset;
    let wheel_scrolled = ui.input(|inp| {
        inp.raw_scroll_delta.length_sq() > 0.01 || inp.smooth_scroll_delta.length_sq() > 0.01
    });
    if wheel_scrolled || state.rail.dragging || explicit_scroll.is_some() || jump {
        state.selection_popover.dismiss();
    }

    let out = ui
        .allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(scroll_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_min_size(scroll_rect.size());
                area.show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(inner_side_pad);
                        ui.vertical(|ui| {
                            ui.set_width(inner_col_w);
                            ui.spacing_mut().item_spacing.y = 6.0;
                            ui.add_space(FIRST_MSG_TOP_PAD);
                            if top_spacer > 0.0 {
                                ui.add_space(top_spacer);
                            }
                            let first_shown = messages.iter().position(|m| !is_ready_banner(m));
                            for i in render_range.clone() {
                                let msg = &messages[i];
                                if is_ready_banner(msg) {
                                    state.measured_heights.insert(msg_key(i, msg), 0.0);
                                    continue;
                                }
                                let before_y = ui.cursor().top();
                                if Some(i) != first_shown {
                                    ui.add_space(TURN_GAP);
                                }
                                let turn_top = ui.cursor().top();
                                let last = Some(i) == last_assistant_idx;
                                let open_promise =
                                    last && state.turn_continuing && is_open_promise(msg);
                                let is_active_assistant = last
                                    && (msg.is_placeholder()
                                        || open_promise
                                        || state.waiting_model_since.is_some());
                                // While the last assistant turn streams or reveals, lay it out
                                // no shorter than it has already been (grow-only).
                                // Keyed by position: the placeholder -> final swap keeps it.
                                let live_key = format!("turn:{i}");
                                let live = last
                                    && msg.role != "user"
                                    && (is_active_assistant || state.reveal.has_active());
                                let floor = state
                                    .live_turn_floor
                                    .as_ref()
                                    .filter(|f| live && f.key == live_key)
                                    .map_or(0.0, |f| f.h);
                                // Measure the content itself (not the cursor, which includes
                                // the trailing item spacing and would ratchet the floor up
                                // every frame).
                                // Measured before the floor is applied, which would otherwise
                                // echo back and never let slack go.
                                let natural_h = column_block(ui, inner_col_w, floor, |ui| {
                                    message(
                                        ui,
                                        t,
                                        i,
                                        msg,
                                        inner_col_w,
                                        is_active_assistant,
                                        messages,
                                        state,
                                    );
                                });
                                let turn_bot = ui.cursor().top();
                                if live {
                                    let now_t = ui.input(|inp| inp.time);
                                    let mut f = match state.live_turn_floor.take() {
                                        Some(f) if f.key == live_key => f,
                                        _ => LiveTurnFloor::new(live_key, 0.0, now_t),
                                    };
                                    if f.update(natural_h, now_t) {
                                        ui.ctx().request_repaint();
                                    }
                                    state.live_turn_floor = Some(f);
                                } else if state
                                    .live_turn_floor
                                    .as_ref()
                                    .is_some_and(|f| f.key == live_key)
                                {
                                    state.live_turn_floor = None;
                                }
                                let turn_rect = Rect::from_min_max(
                                    Pos2::new(ui.min_rect().left() - 8.0, turn_top - 4.0),
                                    Pos2::new(
                                        ui.min_rect().left() + inner_col_w + 8.0,
                                        turn_bot + 4.0,
                                    ),
                                );
                                // 0.9s violet turn-flash highlight after rail/reply jump.
                                let flash_a = state.rail.flash_alpha(i, ui.ctx(), reduce_motion);
                                if flash_a > 0.004 {
                                    ui.painter().rect_filled(
                                        turn_rect,
                                        palette::R_CARD,
                                        Color32::from_rgba_unmultiplied(
                                            0x7C,
                                            0x4D,
                                            0xFF,
                                            (flash_a * 255.0) as u8,
                                        ),
                                    );
                                }
                                // Track pointer drag/multi-click selection for the floating selection popover.
                                if !wheel_scrolled && !state.rail.dragging {
                                    let sel_gesture = ui.input(|inp| {
                                        if !inp.pointer.primary_released() {
                                            return false;
                                        }
                                        let moved = inp
                                            .pointer
                                            .press_origin()
                                            .zip(inp.pointer.interact_pos())
                                            .is_some_and(|(a, b)| a.distance(b) > 3.0);
                                        let multi_click = inp
                                            .pointer
                                            .button_double_clicked(egui::PointerButton::Primary)
                                            || inp.pointer.button_triple_clicked(
                                                egui::PointerButton::Primary,
                                            );
                                        moved || multi_click
                                    });
                                    if sel_gesture {
                                        if let Some(pos) =
                                            ui.input(|inp| inp.pointer.interact_pos())
                                        {
                                            if scroll_rect.contains(pos)
                                                && turn_rect.contains(pos)
                                                && !msg.text.trim().is_empty()
                                            {
                                                let has_sel =
                                                    egui::text_selection::LabelSelectionState::load(
                                                        ui.ctx(),
                                                    )
                                                    .has_selection();
                                                if has_sel {
                                                    let author = if msg.role == "user" {
                                                        "You"
                                                    } else {
                                                        "Petard"
                                                    };
                                                    state.selection_popover.active =
                                                        Some(ActiveTextSelection {
                                                            msg_id: msg_key(i, msg),
                                                            author: author.to_string(),
                                                            snippet: clip(&msg.text, 120),
                                                            anchor: pos,
                                                        });
                                                }
                                            }
                                        }
                                    }
                                }
                                let measured = (turn_bot - before_y).max(16.0);
                                state.measured_heights.insert(msg_key(i, msg), measured);
                            }
                            if bottom_spacer > 0.0 {
                                ui.add_space(bottom_spacer);
                            }
                            ui.add_space(BOTTOM_PAD);
                        });
                    });
                })
            },
        )
        .inner;
    // Alt+Up / Alt+Down: the turn rail's previous / next prompt step.
    if let Some(dir) = turn_step {
        if let Some(target) = turn_rail::step_user_turn(&rail_entries, out.state.offset.y, dir) {
            if let Some(entry) = rail_entries.iter().find(|e| e.msg_idx == target) {
                state.selection_popover.dismiss();
                state.rail.trigger_flash(target);
                state.pending_scroll_y = Some((entry.y_start - 12.0).max(0.0));
                state.pin_to_bottom = false;
                ui.ctx().request_repaint();
            }
        }
    }
    state.autoscrolling = crate::shell::middle_autoscroll(ui, &out);
    if state.autoscrolling {
        state.pin_to_bottom = false;
    }

    if state.reveal.has_active() {
        ui.ctx().request_repaint_after(REVEAL_REPAINT);
    } else if state.waiting_model_since.is_some() || state.running_step.is_some() {
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
    if (out.state.offset.y - prev_offset_y).abs() > 0.5 {
        state.selection_popover.dismiss();
    }
    state.observe(
        out.state.offset.y,
        out.inner_rect.height(),
        out.content_size.y,
        messages.len(),
    );

    // Smooth top-edge gradient fade scrim + subtle elevation shadow dissolving scrolled messages
    // cleanly under the top border of the rounded workspace island (pointer-event transparent).
    let column_x = egui::Rangef::new(
        scroll_rect.left() + inner_side_pad,
        scroll_rect.left() + inner_side_pad + inner_col_w,
    );
    paint_top_scroll_scrim(
        ui.painter(),
        scroll_rect,
        column_x,
        show_rail,
        out.state.offset.y,
    );
    let below_px = (out.content_size.y - out.inner_rect.height() - out.state.offset.y).max(0.0);
    paint_bottom_scroll_scrim(ui.painter(), scroll_rect, column_x, show_rail, below_px);

    // Semantic Turn Rail on the right side of the `#08090D` chat well.
    if show_rail {
        let rail_out = turn_rail::show_turn_rail(
            ui,
            rail_rect,
            &rail_entries,
            out.state.offset.y,
            out.inner_rect.height(),
            out.content_size.y,
            &mut state.rail,
            reduce_motion,
        );
        if let Some(offset) = rail_out.scroll_to_offset {
            state.selection_popover.dismiss();
            state.pending_scroll_y = Some(offset);
            state.pin_to_bottom = false;
            ui.ctx().request_repaint();
        }
        if let Some(target_idx) = rail_out.jump_to_msg {
            if let Some(entry) = rail_entries.iter().find(|e| e.msg_idx == target_idx) {
                state.selection_popover.dismiss();
                state.pending_scroll_y = Some((entry.y_start - 12.0).max(0.0));
                state.pin_to_bottom = false;
                ui.ctx().request_repaint();
            }
        }
    }

    // Find bar over the top-right of the transcript.
    if state.find.open {
        let bar = Rect::from_min_size(
            Pos2::new(
                (scroll_rect.right() - super::find::BAR_W - 12.0).max(scroll_rect.left()),
                scroll_rect.top() + 8.0,
            ),
            Vec2::new(super::find::BAR_W, super::find::BAR_H),
        );
        let n = find_hits.len();
        match super::find::draw_bar(ui, t, bar, &mut state.find, n) {
            Some(super::find::FindStep::Close) => {
                state.find.open = false;
                super::find::set_term(ui.ctx(), None);
            }
            Some(super::find::FindStep::Next) if n > 0 => {
                state.find.current = (state.find.current + 1) % n;
                find_goto = true;
            }
            Some(super::find::FindStep::Prev) if n > 0 => {
                state.find.current = (state.find.current + n - 1) % n;
                find_goto = true;
            }
            _ => {}
        }
    }
    if let Some(&hit) = find_hits.get(state.find.current).filter(|_| find_goto) {
        let y = find_hit_y(state, messages, hit);
        state.selection_popover.dismiss();
        state.pending_scroll_y = Some(y);
        state.pin_to_bottom = false;
        state.rail.trigger_flash(hit.msg);
        state.find.settle = Some(super::find::Settle {
            hit,
            y,
            frames: super::find::SETTLE_FRAMES,
        });
        ui.ctx().request_repaint();
    } else if let Some(mut settle) = state.find.settle.take() {
        // Messages drawn on the way in replace estimated heights with measured ones and move
        // the target: re-aim until it holds still, unless the reader scrolls away.
        let keep = state.find.open
            && !wheel_scrolled
            && !state.rail.dragging
            && settle.frames > 0
            && settle.hit.msg < messages.len();
        if keep {
            let y = find_hit_y(state, messages, settle.hit);
            if (y - settle.y).abs() > 4.0 {
                state.pending_scroll_y = Some(y);
                settle.y = y;
            }
            settle.frames -= 1;
            state.find.settle = Some(settle);
            ui.ctx().request_repaint();
        }
    }
    super::find::set_term(ui.ctx(), None);

    // Floating selection popover (`↩ Reply` / `Copy`).
    let sel_out = popups::show_selection_popover(ui.ctx(), &mut state.selection_popover);
    if let Some((author, snippet, msg_id)) = sel_out.reply_quote {
        state
            .pending_actions
            .push(StreamAction::ReplyTo(ChatReplyQuote {
                author,
                snippet,
                msg_id: Some(msg_id),
            }));
    }
    if sel_out.copied {
        state
            .pending_actions
            .push(StreamAction::Toast("Copied selection".into()));
    }

    // Floating `↓ Live` pill anchored bottom-right, clear of the Turn Rail.
    if !state.pin_to_bottom
        && jump_pill(
            ui,
            t,
            out.inner_rect,
            state.has_new_output(messages.len())
                || state.reveal.has_active()
                || state.turn_continuing,
        )
    {
        state.request_jump();
        ui.ctx().request_repaint();
    }
}

/// Scroll offset that brings a find hit into view: its message's top, plus how far into
/// the message the match sits, keeping a little of the text above it visible.
fn find_hit_y(state: &StreamState, messages: &[ChatMessage], hit: super::find::FindHit) -> f32 {
    let top = msg_top_y(state, messages, hit.msg);
    let h = messages.get(hit.msg).map_or(0.0, |m| {
        state
            .measured_heights
            .get(&msg_key(hit.msg, m))
            .copied()
            .unwrap_or(DEFAULT_EST_MSG_H)
    });
    (top + hit.frac * h - 80.0).max(top - 14.0).max(0.0)
}

/// Content y of message `target` from the measured (or estimated) heights before it.
fn msg_top_y(state: &StreamState, messages: &[ChatMessage], target: usize) -> f32 {
    messages[..target.min(messages.len())]
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            state
                .measured_heights
                .get(&msg_key(idx, m))
                .copied()
                .unwrap_or(DEFAULT_EST_MSG_H + TURN_GAP)
        })
        .sum()
}

/// A prompt Retry or Edit may rewind to: one the user sent to the primary agent (not a
/// mid-turn steer) that the host has recorded.
/// A prompt the user wrote, as the host records it: not a steer, not review feedback.
fn is_prompt(m: &ChatMessage) -> bool {
    m.role == "user"
        && !m
            .status
            .as_deref()
            .is_some_and(|s| s.starts_with("steer") || s == "review")
}

fn is_rewindable(m: &ChatMessage) -> bool {
    m.id > 0 && m.agent_id == super::client::PRIMARY_ID && is_prompt(m)
}

/// Id of the newest review record (`status: review`: Reject feedback or an Approve note),
/// 0 when there is none. A rewind to a
/// prompt at or before it would drop that human review record, so none is offered.
pub fn rewind_floor(messages: &[ChatMessage]) -> u64 {
    messages
        .iter()
        .filter(|m| m.status.as_deref() == Some("review"))
        .map(|m| m.id)
        .max()
        .unwrap_or(0)
}

/// `(response id, prompt id)` when the thread ends in a finished response to a prompt
/// Retry can run again.
pub fn retry_target(messages: &[ChatMessage]) -> Option<(u64, u64)> {
    let last = messages.last()?;
    if last.role != "assistant" || last.id == 0 || last.status.as_deref() == Some("running") {
        return None;
    }
    // The last real prompt: a steer or review feedback after it is part of its turn.
    let prompt = messages.iter().rev().find(|m| is_prompt(m))?;
    (is_rewindable(prompt) && prompt.id > rewind_floor(messages)).then_some((last.id, prompt.id))
}

fn msg_key(idx: usize, msg: &ChatMessage) -> String {
    if msg.id > 0 {
        format!("id:{}", msg.id)
    } else {
        format!("idx:{idx}")
    }
}

#[allow(clippy::too_many_arguments)]
fn message(
    ui: &mut Ui,
    t: &Tokens,
    idx: usize,
    msg: &ChatMessage,
    col_w: f32,
    is_active_assistant: bool,
    all_messages: &[ChatMessage],
    state: &mut StreamState,
) {
    let key = msg_key(idx, msg);
    match msg.role.as_str() {
        "user" => user_message(ui, t, &key, msg, col_w, all_messages, state),
        "system" if msg.is_summary() => summary_card(ui, t, &key, msg, state),
        "system" => {
            ui.add(
                Label::new(
                    RichText::new(&msg.text)
                        .color(palette::TEXT_MUTED)
                        .size(12.0),
                )
                .wrap(),
            );
        }
        _ => assistant_message(ui, t, &key, msg, is_active_assistant, state),
    }
}

/// Lines of a collapsed summary card.
const SUMMARY_PREVIEW_LINES: usize = 3;

/// Compact count: `12.3k`.
fn compact_count(n: u64) -> String {
    if n >= 10_000 {
        format!("{:.0}k", n as f64 / 1000.0)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// One line about a summary: what it replaced and what it cost.
pub(crate) fn summary_meta(msg: &ChatMessage) -> String {
    let mut parts = Vec::new();
    if let Some(info) = msg.compaction.as_ref() {
        if info.automatic {
            parts.push(match info.tokens_before {
                Some(n) => format!("automatic at {} tokens", compact_count(n)),
                None => "automatic".to_string(),
            });
        }
        parts.push(format!(
            "replaced {} message{}",
            info.replaced_messages,
            if info.replaced_messages == 1 { "" } else { "s" }
        ));
        if info.kept_tail_turns > 0 {
            parts.push(format!(
                "kept the last {} turn{}",
                info.kept_tail_turns,
                if info.kept_tail_turns == 1 { "" } else { "s" }
            ));
        }
    }
    if let Some(model) = msg.model.as_deref().filter(|m| !m.is_empty()) {
        parts.push(model.to_string());
    }
    if let Some(u) = msg.usage.as_ref() {
        let mut tok = format!("{} in", compact_count(u.prompt_tokens));
        if let Some(c) = u.cached_tokens.filter(|c| *c > 0) {
            tok.push_str(&format!(" ({} cached)", compact_count(c)));
        }
        tok.push_str(&format!(", {} out", compact_count(u.completion_tokens)));
        parts.push(tok);
    }
    parts.join(" · ")
}

/// A chat summary: a distinct card standing in for the older conversation. Collapsed it
/// shows the first lines; the header expands it to the full summary.
fn summary_card(ui: &mut Ui, t: &Tokens, key: &str, msg: &ChatMessage, state: &mut StreamState) {
    let card_key = format!("summary:{key}");
    let open = state.expanded_delegations.contains(&card_key);
    egui::Frame::NONE
        .fill(palette::SURFACE_1)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let hdr = ui
                .horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.style_mut().interaction.selectable_labels = false;
                    ui.label(
                        RichText::new("Conversation summary")
                            .size(12.5)
                            .strong()
                            .color(palette::VIOLET_TEXT),
                    );
                    let meta = summary_meta(msg);
                    if !meta.is_empty() {
                        ui.add(
                            Label::new(RichText::new(meta).size(11.0).color(palette::TEXT_MUTED))
                                .truncate(),
                        );
                    }
                })
                .response
                .interact(Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(if open {
                    "Collapse the summary"
                } else {
                    "Show the full summary"
                });
            if hdr.clicked() {
                if open {
                    state.expanded_delegations.remove(&card_key);
                } else {
                    state.expanded_delegations.insert(card_key.clone());
                }
            }
            ui.add_space(6.0);
            if open {
                let file_index = state.file_index_cache.as_ref().map(|(_, _, idx)| idx);
                let md_out = markdown::render_with_index(
                    ui,
                    t,
                    key,
                    &msg.text,
                    state.copied_feedback.as_ref(),
                    &mut state.expanded_code,
                    file_index,
                );
                if let Some(copied) = md_out.copied_key {
                    state.copied_feedback = Some((copied, Instant::now()));
                }
                if let Some(archive) = msg.compaction.as_ref().and_then(|c| c.archive.as_deref()) {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Original messages: {archive}"))
                            .size(11.0)
                            .monospace()
                            .color(palette::TEXT_MUTED),
                    );
                }
            } else {
                let preview: String = msg
                    .text
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .take(SUMMARY_PREVIEW_LINES)
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    );
                ui.add(
                    Label::new(
                        RichText::new(preview)
                            .size(12.5)
                            .color(palette::TEXT_SECONDARY),
                    )
                    .wrap(),
                );
            }
        });
}

/// `(floor, ceiling)` for a user bubble in a column of `col_w`.
///
/// A minimized window reports a column of 0 or a few points. The 48 pt floor must
/// not sit above that ceiling: `f32::clamp` panics when `min > max`.
/// One sent attachment under a user bubble: image or file glyph, name, size.
/// One sent-attachment chip. `id` is stable per message and chip, so a press that began on
/// another widget (the composer's Send button, a shelf chip that just went away) can never
/// complete as a click here once this chip appears under the pointer.
fn attachment_chip(
    ui: &mut Ui,
    id: egui::Id,
    a: &super::client::ChatAttachmentMeta,
) -> egui::Response {
    let label = clip(&a.label, 28);
    let size = if a.bytes > 0 {
        super::chips::human_bytes(a.bytes as usize)
    } else {
        String::new()
    };
    let font = FontId::monospace(11.0);
    let text_w = ui.fonts(|f| {
        f.layout_no_wrap(label.clone(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let size_w = if size.is_empty() {
        0.0
    } else {
        ui.fonts(|f| {
            f.layout_no_wrap(size.clone(), FontId::monospace(10.0), Color32::WHITE)
                .size()
                .x
        }) + 6.0
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(text_w + size_w + 32.0, 22.0), Sense::hover());
    let resp = ui.interact(rect, id, Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(
            rect,
            CornerRadius::same(6),
            if hovered {
                palette::SURFACE_3
            } else {
                palette::SURFACE_2
            },
        );
        let ic = egui::pos2(rect.left() + 12.0, rect.center().y);
        let ink = palette::TEAL_TEXT;
        if a.is_image() {
            super::chips::paint_image_glyph(p, ic, ink);
        } else {
            crate::icons::paint_file_icon(p, ic, ink);
        }
        p.text(
            egui::pos2(rect.left() + 23.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &label,
            font,
            if hovered {
                palette::TEXT_HEADING
            } else {
                palette::TEXT_SECONDARY
            },
        );
        if !size.is_empty() {
            p.text(
                egui::pos2(rect.right() - 8.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                size,
                FontId::monospace(10.0),
                palette::TEXT_MUTED,
            );
        }
    }
    let tip = match a.path.as_deref() {
        Some(path) => format!("{path} (workspace file) · click to open"),
        None => format!("{} · {} · click to preview", a.label, a.media_type),
    };
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("Attachment {}", a.label),
        )
    });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
}

fn user_bubble_span(col_w: f32) -> (f32, f32) {
    let col_w = if col_w.is_finite() {
        col_w.max(0.0)
    } else {
        0.0
    };
    let max_w = (col_w * USER_MAX_FRAC).max(120.0).min(col_w);
    let floor = 48.0_f32.min(max_w);
    (floor, max_w)
}

fn user_message(
    ui: &mut Ui,
    t: &Tokens,
    key: &str,
    msg: &ChatMessage,
    col_w: f32,
    all_messages: &[ChatMessage],
    state: &mut StreamState,
) {
    let (floor, max_w) = user_bubble_span(col_w);
    let font = FontId::proportional(14.0);
    let text_w = ui
        .fonts(|f| {
            f.layout(
                msg.text.clone(),
                font.clone(),
                palette::TEXT_HEADING,
                (max_w - 30.0).max(0.0),
            )
        })
        .size()
        .x;
    let badge = user_status_badge(msg, t);
    let badge_w = badge.map_or(0.0, |(label, _)| {
        ui.fonts(|f| {
            f.layout_no_wrap(label.to_string(), FontId::monospace(10.0), Color32::WHITE)
                .size()
                .x
        }) + 12.0
    });
    let pill_w = (text_w.max(badge_w) + 30.0).clamp(floor, max_w.max(floor));
    let inner_w = (pill_w - 30.0).max(0.0);
    let left_gap = (col_w - pill_w).max(0.0);

    ui.vertical(|ui| {
        ui.set_width(col_w);
        ui.spacing_mut().item_spacing.y = 6.0;

        // 1. Optional Reply Quote Tag (`Replying to Petard: "..."`) above bubble.
        if let Some(reply) = msg.reply_to.as_ref() {
            let tag_txt = format!(
                "Replying to {}: \"{}\"",
                reply.author,
                clip(&reply.snippet, 64)
            );
            ui.allocate_ui_with_layout(
                Vec2::new(col_w, 24.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let resp = palette::flat_icon_pill_button(
                        ui,
                        Some(palette::GlyphIcon::ReplyBranch),
                        &tag_txt,
                        FontId::proportional(11.5),
                        palette::VIOLET_TINT,
                        palette::VIOLET_TINT_HI,
                        palette::VIOLET_TEXT,
                        palette::VIOLET_TEXT,
                        Vec2::new(10.0, 4.0),
                        CornerRadius::same(7),
                    )
                    .on_hover_text("Jump to referenced turn");
                    if resp.clicked() {
                        if let Some(target_id) = reply.msg_id.as_deref() {
                            if let Some(target_idx) = all_messages
                                .iter()
                                .enumerate()
                                .position(|(idx, m)| msg_key(idx, m) == target_id)
                            {
                                let y = msg_top_y(state, all_messages, target_idx);
                                state.pending_scroll_y = Some((y - 14.0).max(0.0));
                                state.rail.trigger_flash(target_idx);
                            }
                        }
                    }
                },
            );
        }

        // 2. Optional Selection Attachment Card (flush `.selection-head` + `.selection-code`).
        if let Some(sel) = msg.selection.as_ref() {
            let card_w = max_w.min(560.0);
            let card_gap = (col_w - card_w).max(0.0);
            ui.horizontal_top(|ui| {
                ui.add_space(card_gap);
                Frame::NONE
                    .fill(palette::SURFACE_1)
                    .corner_radius(palette::R_CARD)
                    .inner_margin(egui::Margin::ZERO)
                    .show(ui, |ui| {
                        ui.set_width(card_w.max(120.0));
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let head_round = if sel.code.trim().is_empty() {
                            palette::R_CARD
                        } else {
                            CornerRadius {
                                nw: 10,
                                ne: 10,
                                sw: 0,
                                se: 0,
                            }
                        };
                        let head_resp = Frame::NONE
                            .fill(palette::VIOLET_TINT)
                            .corner_radius(head_round)
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let (ic_r, _) =
                                        ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                                    palette::paint_glyph_icon(
                                        ui.painter(),
                                        ic_r.center(),
                                        palette::GlyphIcon::Target,
                                        palette::VIOLET_TEXT,
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "Selection · {} :{}–{}",
                                            sel.path, sel.start_line, sel.end_line
                                        ))
                                        .monospace()
                                        .size(11.2)
                                        .color(palette::VIOLET_TEXT),
                                    );
                                });
                            })
                            .response
                            .interact(Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text("Open selection in file viewer");
                        if head_resp.clicked() {
                            state.pending_links.push(StreamDeepLink::FilePath {
                                path: sel.path.clone(),
                                line: Some(sel.start_line),
                            });
                        }
                        if !sel.code.trim().is_empty() {
                            Frame::NONE
                                .fill(palette::INSET_BG)
                                .corner_radius(CornerRadius {
                                    nw: 0,
                                    ne: 0,
                                    sw: 10,
                                    se: 10,
                                })
                                .inner_margin(egui::Margin::symmetric(11, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    let preview: String =
                                        sel.code.lines().take(8).collect::<Vec<_>>().join("\n");
                                    ui.add(
                                        Label::new(
                                            RichText::new(preview)
                                                .font(FontId::monospace(11.3))
                                                .color(palette::TEXT_SECONDARY),
                                        )
                                        .wrap(),
                                    );
                                });
                        }
                    });
            });
        }

        // 2b. Attachments sent with this message: right-aligned chips that open a preview.
        if !msg.attachments.is_empty() {
            ui.allocate_ui_with_layout(
                Vec2::new(col_w, 24.0),
                egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
                |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                    for (i, a) in msg.attachments.iter().enumerate().rev() {
                        let id = egui::Id::new(("chat_sent_attachment", key, i));
                        // Pointer clicks only: the Enter that sent the message must not open it.
                        if attachment_chip(ui, id, a).clicked_by(egui::PointerButton::Primary) {
                            state
                                .pending_actions
                                .push(StreamAction::OpenAttachment(a.clone()));
                        }
                    }
                },
            );
        }

        // Edit and resend (#269): the bubble becomes an editor until it is sent or cancelled.
        if state.editing.as_ref().is_some_and(|e| e.id == msg.id) {
            let later = all_messages
                .iter()
                .position(|m| m.id == msg.id)
                .map_or(0, |i| all_messages.len() - i - 1);
            prompt_editor(ui, t, col_w, max_w, later, state);
            return;
        }

        // 3. Asymmetric `SURFACE_2` (`12 12 4 12`) user bubble (`TEXT_HEADING`, `14pt`).
        let mut bubble_rect = Rect::NOTHING;
        ui.horizontal_top(|ui| {
            ui.add_space(left_gap);
            bubble_rect = Frame::NONE
                .fill(USER_MSG_BG)
                .corner_radius(palette::R_USER_BUBBLE)
                .inner_margin(egui::Margin::symmetric(15, 10))
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 5.0;
                        if let Some((label, color)) = badge {
                            steer_pill(ui, label, color);
                        }
                        let mut job = egui::text::LayoutJob::default();
                        job.append(
                            &msg.text,
                            0.0,
                            egui::TextFormat {
                                font_id: font.clone(),
                                color: palette::TEXT_HEADING,
                                line_height: Some(22.0),
                                ..Default::default()
                            },
                        );
                        crate::chat::find::highlight_active(ui.ctx(), &mut job);
                        ui.add(Label::new(job).wrap());
                    });
                })
                .response
                .rect;
        });
        let editable = state.rewind_ready && msg.id > state.rewind_floor && is_rewindable(msg);
        if let Some(action) = bubble_menu(ui, t, key, bubble_rect, BubbleKind::User, editable) {
            apply_bubble_action(ui, state, key, msg, BubbleKind::User, action);
        }

        // 4. Quiet right-aligned icon-only `Reply · Reuse · Copy` strip beneath user bubble.
        ui.allocate_ui_with_layout(
            Vec2::new(col_w, 22.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let copy_key = format!("user_copy:{key}");
                let just_copied = state
                    .copied_feedback
                    .as_ref()
                    .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
                let (c_ic, c_tip, c_col) = if just_copied {
                    (palette::GlyphIcon::Check, "Copied", palette::GREEN_TEXT)
                } else {
                    (palette::GlyphIcon::Copy, "Copy prompt", palette::TEXT_MUTED)
                };
                if palette::ghost_icon_button(ui, c_ic, c_col, c_tip).clicked() {
                    ui.ctx().copy_text(msg.text.clone());
                    state.copied_feedback = Some((copy_key, Instant::now()));
                }
                if editable
                    && palette::ghost_icon_button(
                        ui,
                        palette::GlyphIcon::Edit,
                        palette::TEXT_MUTED,
                        "Edit and resend this prompt",
                    )
                    .clicked()
                {
                    state.editing = Some(PromptEdit::of(msg));
                }
                if palette::ghost_icon_button(
                    ui,
                    palette::GlyphIcon::Reuse,
                    palette::TEXT_MUTED,
                    "Reuse: load prompt into composer",
                )
                .clicked()
                {
                    state.pending_reuse = Some(msg.text.clone());
                }
                if palette::ghost_icon_button(
                    ui,
                    palette::GlyphIcon::Reply,
                    palette::TEXT_MUTED,
                    "Reply: quote this prompt in composer",
                )
                .clicked()
                {
                    state
                        .pending_actions
                        .push(StreamAction::ReplyTo(ChatReplyQuote {
                            author: "You".into(),
                            snippet: clip(&msg.text, 90),
                            msg_id: Some(key.to_string()),
                        }));
                }
            },
        );
    });
}

/// Which side of the transcript a message bubble sits on; picks its right-click menu items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BubbleKind {
    User,
    Assistant,
}

/// What the message-bubble right-click menu asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BubbleAction {
    /// The message as written (Markdown for responses).
    Copy,
    /// The message with Markdown markers stripped.
    CopyPlain,
    Reply,
    /// Load a sent prompt back into the composer.
    Reuse,
    /// Edit a sent prompt in place and send it again (#269).
    Edit,
    /// Run the last prompt again (#269).
    Retry,
}

/// Rows of the bubble menu, in order; `None` is a separator. `rewind` adds Edit (prompts)
/// or Retry (the last response) when the thread can take them now.
fn bubble_menu_rows(kind: BubbleKind, rewind: bool) -> Vec<Option<(&'static str, BubbleAction)>> {
    let mut rows = match kind {
        BubbleKind::User => vec![
            Some(("Copy", BubbleAction::Copy)),
            Some(("Copy as plain text", BubbleAction::CopyPlain)),
            None,
            Some(("Reply", BubbleAction::Reply)),
            Some(("Reuse prompt", BubbleAction::Reuse)),
        ],
        BubbleKind::Assistant => vec![
            Some(("Copy as Markdown", BubbleAction::Copy)),
            Some(("Copy as plain text", BubbleAction::CopyPlain)),
            None,
            Some(("Reply", BubbleAction::Reply)),
        ],
    };
    if rewind {
        rows.push(Some(match kind {
            BubbleKind::User => ("Edit and resend", BubbleAction::Edit),
            BubbleKind::Assistant => ("Retry", BubbleAction::Retry),
        }));
    }
    rows
}

/// Right-click menu over a message bubble (#268). The bubble keeps its own clicks, so text
/// selection and links inside still work.
fn bubble_menu(
    ui: &Ui,
    t: &Tokens,
    key: &str,
    region: Rect,
    kind: BubbleKind,
    rewind: bool,
) -> Option<BubbleAction> {
    let mut picked = None;
    shell::themed_region_menu(ui, egui::Id::new(("chat_bubble_menu", key)), region, |ui| {
        for row in bubble_menu_rows(kind, rewind) {
            match row {
                Some((label, action)) => {
                    if shell::themed_menu_item(ui, t, shell::MenuItem::new(label)) {
                        picked = Some(action);
                    }
                }
                None => shell::themed_menu_separator(ui),
            }
        }
        picked.is_some()
    });
    picked
}

fn apply_bubble_action(
    ui: &Ui,
    state: &mut StreamState,
    key: &str,
    msg: &ChatMessage,
    kind: BubbleKind,
    action: BubbleAction,
) {
    let (copy_key, author) = match kind {
        BubbleKind::User => (format!("user_copy:{key}"), "You"),
        BubbleKind::Assistant => (format!("asst_copy:{key}"), "Petard"),
    };
    match action {
        BubbleAction::Copy | BubbleAction::CopyPlain => {
            let text = if action == BubbleAction::Copy {
                msg.text.clone()
            } else {
                markdown::plain_text(&msg.text)
            };
            ui.ctx().copy_text(text);
            // Flash the bubble's own Copy icon, as the hover button does.
            state.copied_feedback = Some((copy_key, Instant::now()));
        }
        BubbleAction::Reply => state
            .pending_actions
            .push(StreamAction::ReplyTo(ChatReplyQuote {
                author: author.into(),
                snippet: clip(&msg.text, 90),
                msg_id: Some(key.to_string()),
            })),
        BubbleAction::Reuse => state.pending_reuse = Some(msg.text.clone()),
        BubbleAction::Edit => state.editing = Some(PromptEdit::of(msg)),
        BubbleAction::Retry => {
            if let Some((_, prompt)) = state.retry_for {
                state.pending_actions.push(StreamAction::Resend {
                    rewind_to: prompt,
                    message: None,
                });
            }
        }
    }
}

impl PromptEdit {
    fn of(msg: &ChatMessage) -> Self {
        Self {
            id: msg.id,
            draft: msg.text.clone(),
            edit_id: None,
        }
    }
}

/// The in-place editor for a sent prompt (#269): Enter sends and Shift+Enter breaks the line,
/// as in the composer; Esc cancels. `later` counts the messages the resend drops.
fn prompt_editor(
    ui: &mut Ui,
    t: &Tokens,
    col_w: f32,
    max_w: f32,
    later: usize,
    state: &mut StreamState,
) {
    let Some(edit) = state.editing.as_mut() else {
        return;
    };
    let focused = edit
        .edit_id
        .is_some_and(|id| ui.ctx().memory(|m| m.has_focus(id)));
    let (mut send, mut cancel) = (false, false);
    if focused {
        // Read before the field draws, so it never inserts the newline or drops focus.
        ui.input_mut(|i| {
            // `consume_key` ignores Shift, so look at the key's own modifiers first.
            let plain_enter = i.events.iter().any(|e| {
                matches!(e, egui::Event::Key { key: egui::Key::Enter, pressed: true, modifiers, .. }
                    if !modifiers.shift)
            });
            send = plain_enter && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            cancel = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        });
    }
    ui.horizontal_top(|ui| {
        ui.add_space((col_w - max_w).max(0.0));
        ui.vertical(|ui| {
            ui.set_width(max_w);
            ui.spacing_mut().item_spacing.y = 6.0;
            let resp = crate::widgets::themed_text_area(
                ui,
                t,
                ("chat_prompt_edit", edit.id),
                &mut edit.draft,
                "Edit the prompt",
                max_w,
                2,
                false,
            );
            if edit.edit_id.is_none() {
                resp.request_focus();
            }
            edit.edit_id = Some(resp.id);
            let note = match later {
                0 => "Sends the edited prompt.".to_string(),
                1 => "Replaces this prompt and its response; workspace changes stay.".to_string(),
                n => format!(
                    "Replaces this prompt and the {n} messages after it; workspace changes stay."
                ),
            };
            ui.add(
                Label::new(
                    RichText::new(note)
                        .font(FontId::proportional(11.5))
                        .color(palette::TEXT_MUTED),
                )
                .wrap(),
            );
            ui.allocate_ui_with_layout(
                Vec2::new(max_w, shell::CONTROL_HEIGHT),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let can_send = !edit.draft.trim().is_empty();
                    send |=
                        crate::widgets::themed_primary_button(ui, t, "Send", can_send).clicked();
                    cancel |=
                        crate::widgets::themed_secondary_button(ui, t, "Cancel", true).clicked();
                },
            );
        });
    });
    let draft = edit.draft.trim().to_string();
    if send && !draft.is_empty() {
        let rewind_to = edit.id;
        state.editing = None;
        state.pending_actions.push(StreamAction::Resend {
            rewind_to,
            message: Some(draft),
        });
    } else if cancel {
        state.editing = None;
    }
}

fn steer_pill(ui: &mut Ui, label: &str, color: Color32) {
    let fill = if color == palette::TEAL_TEXT {
        palette::TEAL_TINT
    } else if color == palette::AMBER_TEXT {
        palette::AMBER_TINT
    } else {
        palette::VIOLET_TINT
    };
    Frame::NONE
        .fill(fill)
        .corner_radius(palette::R_CHIP)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(label)
                        .font(FontId::monospace(10.0))
                        .color(color),
                )
                .extend(),
            );
        });
}

fn user_status_badge(msg: &ChatMessage, _t: &Tokens) -> Option<(&'static str, Color32)> {
    match msg.status.as_deref() {
        Some("steer") => Some(("Steer", palette::TEAL_TEXT)),
        Some("steer_undelivered") => Some(("Steer (undelivered)", palette::AMBER_TEXT)),
        Some("review") => Some(("Review feedback", palette::VIOLET_TEXT)),
        _ => None,
    }
}

/// Formats one host `GateResolution` into a compact 1-line audit pill label + tone.
/// The host only records Mutation Gate resolutions, where F10 (Step) releases the gated
/// write exactly like Approve, so `stepped` reads as `Approved`.
pub fn format_gate_resolution(gr: &GateResolution) -> (String, GateDecisionTone) {
    let raw_decision = gr.decision.as_deref().unwrap_or("resolved");
    let lower = raw_decision.to_ascii_lowercase();
    let (verb, tone) = match lower.as_str() {
        "approve" | "approved" | "step" | "stepped" => ("Approved", GateDecisionTone::Approved),
        "reject" | "rejected" | "deny" | "denied" => ("Rejected", GateDecisionTone::Rejected),
        "resume" | "resumed" => ("Resumed", GateDecisionTone::Approved),
        _ => (raw_decision, GateDecisionTone::Other),
    };

    let mut parts = vec![verb.to_string()];
    if let Some(tool) = gr.tool.as_deref().filter(|s| !s.is_empty()) {
        parts.push(tool.to_string());
    }
    if let Some((addr_str, _)) = parse_gate_addr(gr) {
        if let Some(len) = gr.len.filter(|&n| n > 0) {
            parts.push(format!("{addr_str} ({len}B)"));
        } else {
            parts.push(addr_str);
        }
    } else if let Some(summary) = gr.summary.as_deref().filter(|s| !s.is_empty()) {
        parts.push(summary.to_string());
    }

    (parts.join(" "), tone)
}

fn parse_gate_addr(gr: &GateResolution) -> Option<(String, u64)> {
    let val = gr.addr.as_ref()?;
    if let Some(n) = val.as_u64() {
        return Some((format!("0x{n:x}"), n));
    }
    let s = val.as_str()?.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if let Ok(n) = u64::from_str_radix(hex, 16) {
            return Some((s.to_string(), n));
        }
    }
    None
}

fn render_gate_resolutions(
    ui: &mut Ui,
    _t: &Tokens,
    resolutions: &[GateResolution],
    pending_links: &mut Vec<StreamDeepLink>,
) {
    if resolutions.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.spacing_mut().item_spacing.y = 4.0;
        for gr in resolutions {
            let (label, tone) = format_gate_resolution(gr);
            let (bg, accent) = match tone {
                GateDecisionTone::Approved => (palette::GREEN_TINT, palette::GREEN_TEXT),
                GateDecisionTone::Rejected => (palette::ROSE_TINT, palette::ROSE_TEXT),
                GateDecisionTone::Other => (palette::AMBER_TINT, palette::AMBER_TEXT),
            };
            let addr_link = parse_gate_addr(gr);
            let op_link = gr.op_id.as_deref().filter(|s| !s.is_empty());
            let clickable = addr_link.is_some() || op_link.is_some();

            let resp = Frame::NONE
                .fill(bg)
                .corner_radius(palette::R_CHIP)
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                        ui.painter().circle_filled(dot_rect.center(), 3.0, accent);
                        ui.add(
                            Label::new(
                                RichText::new(&label)
                                    .font(FontId::monospace(10.5))
                                    .color(accent),
                            )
                            .sense(if clickable {
                                Sense::click()
                            } else {
                                Sense::hover()
                            }),
                        )
                    })
                    .inner
                })
                .inner;

            if clickable {
                let tip = if addr_link.is_some() {
                    "Inspect gated address in Memory"
                } else {
                    "Reveal gated op in Console"
                };
                let resp = resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(tip);
                if resp.clicked() {
                    if let Some((raw, addr)) = addr_link {
                        pending_links.push(StreamDeepLink::MemoryAddr { raw, addr });
                    } else if let Some(op_id) = op_link {
                        pending_links.push(StreamDeepLink::ConsoleOp {
                            op_id: op_id.to_string(),
                            tool: gr.tool.clone().unwrap_or_default(),
                        });
                    }
                }
            }
        }
    });
}

fn assistant_message(
    ui: &mut Ui,
    t: &Tokens,
    key: &str,
    msg: &ChatMessage,
    is_active_assistant: bool,
    state: &mut StreamState,
) {
    let waiting_elapsed = if is_active_assistant {
        state.waiting_model_since.map(|at| at.elapsed())
    } else {
        None
    };

    let model_str = msg.model.as_deref().filter(|m| !m.is_empty()).or_else(|| {
        (!state.active_model_label.is_empty()).then_some(state.active_model_label.as_str())
    });

    // Applied after the body: `model_str` keeps `state` borrowed inside it.
    let mut bubble_pick = None;
    ui.vertical(|ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 11.0;

        let mut open_thought_popup = false;
        // 1. Flat Obsidian-Neon Assistant Header: `Petard` + model name + inline Thought button.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new("Petard")
                    .color(palette::VIOLET_TEXT)
                    .strong()
                    .size(13.5),
            );
            if let Some(model) = model_str {
                // Plain muted text: no chip behind it.
                ui.label(
                    RichText::new(model)
                        .font(FontId::monospace(11.0))
                        .color(palette::TEXT_MUTED),
                );
            }
            if timeline::render_thought_button(
                ui,
                key,
                msg,
                waiting_elapsed,
                &mut state.expanded_thinking,
            ) {
                open_thought_popup = true;
            }
        });

        // 2. Interactive Auto-Collapsing Round Explanations (active round reveals in word chunks;
        //    previous rounds collapse cleanly on new round arrival or turn completion).
        let in_progress = msg.is_placeholder()
            || (is_active_assistant && state.turn_continuing && is_open_promise(msg));
        let file_index = state.file_index_cache.as_ref().map(|(_, _, idx)| idx);
        let round_items = timeline::collect_round_explanations(msg);
        if !round_items.is_empty() {
            let force_expand_rounds = state.expanded_thinking.contains(&format!("think:{key}"));
            let round_out = timeline::render_round_explanations(
                ui,
                t,
                key,
                &round_items,
                in_progress,
                force_expand_rounds,
                &mut state.round_collapse,
                &mut state.reveal,
                crate::motion::reduce_motion(),
                &mut state.expanded_code,
                state.copied_feedback.as_ref(),
                file_index,
            );
            if let Some(copied) = round_out.copied_key {
                state.copied_feedback = Some((copied, Instant::now()));
            }
            if let Some(toast) = round_out.copied_toast {
                state.pending_actions.push(StreamAction::Toast(toast));
            }
            state
                .pending_links
                .extend(round_out.clicked_links.into_iter().map(stream_link));
            state
                .background_links
                .extend(round_out.background_links.into_iter().map(stream_link));
        }

        // 3. Borderless `SURFACE_1` Collapsible Tool Group.
        let (tl_links, popup_from_body) = timeline::show_rich_with_header_thought(
            ui,
            t,
            key,
            msg,
            waiting_elapsed,
            &mut state.expanded_thinking,
            &mut state.expanded_groups,
            &mut state.expanded_steps,
        );
        if open_thought_popup || popup_from_body {
            let total_ms: u64 = msg.thinking.iter().filter_map(|s| s.duration_ms).sum();
            let segment_titles: Vec<String> = msg
                .thinking
                .iter()
                .map(|seg| {
                    timeline::derive_reasoning_title_for_round(
                        seg.round,
                        &seg.text,
                        &msg.tool_steps,
                    )
                })
                .collect();
            state.pending_actions.push(StreamAction::OpenThinkingPopup {
                title: "Thinking Trace".into(),
                model: model_str.unwrap_or("").to_string(),
                segments: msg.thinking.clone(),
                segment_titles,
                total_ms,
            });
        }
        for link in tl_links {
            match link {
                TimelineLink::MemoryAddr { raw, addr } => {
                    state
                        .pending_links
                        .push(StreamDeepLink::MemoryAddr { raw, addr });
                }
                TimelineLink::ConsoleOp { op_id, tool } => {
                    state
                        .pending_links
                        .push(StreamDeepLink::ConsoleOp { op_id, tool });
                }
            }
        }

        let live_delegations: &[crate::transport::AgentRunSummary] = if !msg.delegations.is_empty()
        {
            &msg.delegations
        } else if is_active_assistant {
            &state.live_agents
        } else {
            &[]
        };
        if !live_delegations.is_empty() {
            render_delegations(
                ui,
                t,
                key,
                live_delegations,
                &mut state.expanded_delegations,
                &mut state.pending_actions,
            );
        }

        super::todos::render(
            ui,
            key,
            &msg.todos,
            is_active_assistant && in_progress,
            &mut state.expanded_delegations,
        );

        for card in &msg.asks {
            ui.add_space(4.0);
            let live = is_active_assistant && in_progress;
            if let Some((call_id, answers)) =
                super::ask::render(ui, t, card, live, &mut state.ask_drafts)
            {
                state
                    .pending_actions
                    .push(StreamAction::AnswerQuestion { call_id, answers });
            }
        }

        render_gate_resolutions(ui, t, &msg.gate_resolutions, &mut state.pending_links);

        // Placeholders and an open promise closer share the live Burning Flame pill.
        if in_progress {
            let mut elapsed_secs: Option<f32> = None;
            let live = if is_active_assistant {
                let step_key =
                    running_step(msg).map(|s| s.id.clone().unwrap_or_else(|| s.name.clone()));
                if state.running_step.as_ref().map(|(k, _)| k) != step_key.as_ref() {
                    state.running_step = step_key.map(|k| (k, Instant::now()));
                }
                let elapsed = waiting_elapsed
                    .or_else(|| state.running_step.as_ref().map(|(_, at)| at.elapsed()));
                let is_actively_running = state
                    .live_run
                    .as_ref()
                    .is_some_and(|run| matches!(run.state, RunState::Running));
                if is_actively_running {
                    elapsed_secs = elapsed.map(|d| d.as_secs_f32());
                }
                state
                    .live_run
                    .as_ref()
                    .and_then(|run| live_status_line(run, msg, elapsed))
            } else {
                None
            };
            let text = live.unwrap_or_else(|| placeholder_fallback(&msg.text).to_string());
            working::paint_working_pill(ui, &text, elapsed_secs, crate::motion::reduce_motion());
            // The run waits on a terminal prompt only the person can answer (#982).
            let needs_terminal = is_active_assistant
                && state
                    .live_run
                    .as_ref()
                    .is_some_and(|run| run.pause.as_ref().is_some_and(is_terminal_prompt));
            if needs_terminal {
                ui.add_space(4.0);
                if crate::shell::themed_secondary_button(ui, t, "Open Terminal", true)
                    .on_hover_text("Answer the prompt in the dock's Terminal tab")
                    .clicked()
                {
                    state.pending_actions.push(StreamAction::OpenTerminal);
                }
            }
        } else if msg.is_steer_segment() {
            ui.add(
                Label::new(
                    RichText::new(&msg.text)
                        .size(12.5)
                        .color(palette::TEXT_MUTED)
                        .italics(),
                )
                .wrap(),
            );
        } else {
            let reveal_slice = state.reveal.slice(key, &msg.text);
            let file_index = state.file_index_cache.as_ref().map(|(_, _, idx)| idx);
            let md_scope = ui.scope(|ui| {
                markdown::render_with_index(
                    ui,
                    t,
                    key,
                    reveal_slice.text,
                    state.copied_feedback.as_ref(),
                    &mut state.expanded_code,
                    file_index,
                )
            });
            let md_out = md_scope.inner;
            let retry = state.retry_for.is_some_and(|(id, _)| id == msg.id);
            bubble_pick = bubble_menu(
                ui,
                t,
                key,
                md_scope.response.rect,
                BubbleKind::Assistant,
                retry,
            );
            if let Some(copied) = md_out.copied_key {
                state.copied_feedback = Some((copied, Instant::now()));
            }
            if let Some(toast) = md_out.copied_toast {
                state.pending_actions.push(StreamAction::Toast(toast));
            }
            state
                .pending_links
                .extend(md_out.clicked_links.into_iter().map(stream_link));
            state
                .background_links
                .extend(md_out.background_links.into_iter().map(stream_link));

            // 3. Rich Inline Artifacts (Diff Cards + Image/SVG Cards) & Console Build/Test Strips.
            let (diffs, images, strips) = artifacts::extract_turn_extras(&msg.tool_steps);
            if !diffs.is_empty() || !images.is_empty() || !strips.is_empty() {
                let mut art_out = artifacts::render_artifacts(
                    ui,
                    &diffs,
                    &images,
                    state.workspace_root.as_deref(),
                    &mut state.image_cache,
                );
                if !strips.is_empty() {
                    artifacts::render_console_strips(ui, &strips, &mut art_out);
                }
                if let Some(path) = art_out.open_diff {
                    state
                        .pending_actions
                        .push(StreamAction::OpenDiff(Some(path)));
                }
                if let Some((title, path)) = art_out.open_image_popup {
                    state
                        .pending_actions
                        .push(StreamAction::OpenImagePopup { title, path });
                }
                if let Some(op_id) = art_out.open_console {
                    state.pending_links.push(StreamDeepLink::ConsoleOp {
                        op_id: op_id.unwrap_or_default(),
                        tool: String::new(),
                    });
                }
                if art_out.rebuild_and_launch {
                    state.pending_actions.push(StreamAction::RebuildAndLaunch);
                }
                if let Some(toast) = art_out.copied {
                    state.pending_actions.push(StreamAction::Toast(toast));
                }
            }

            if reveal_slice.revealing {
                // Subtle Obsidian-Neon streaming caret + one-click Skip while revealing.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let time_s = ui.input(|i| i.time);
                    let alpha = crate::motion::pulse_alpha(time_s, crate::motion::reduce_motion());
                    let (caret_rect, _) =
                        ui.allocate_exact_size(Vec2::new(3.0, 12.0), Sense::hover());
                    ui.painter().rect_filled(
                        caret_rect,
                        CornerRadius::same(1),
                        palette::TEAL_TEXT.gamma_multiply(alpha),
                    );
                    if palette::subtle_icon_button(ui, None, "Skip", palette::TEXT_MUTED)
                        .on_hover_text("Show full response immediately")
                        .clicked()
                    {
                        state.reveal.finish_key(key);
                        ui.ctx().request_repaint();
                    }
                });
            } else {
                // 4. Flat Obsidian-Neon Turn Footer: icon-only Reply + Copy, then `N rounds · 12.4s · 19.2k tok`.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    if palette::ghost_icon_button(
                        ui,
                        palette::GlyphIcon::Reply,
                        palette::TEXT_MUTED,
                        "Reply to this response",
                    )
                    .clicked()
                    {
                        state
                            .pending_actions
                            .push(StreamAction::ReplyTo(ChatReplyQuote {
                                author: "Petard".into(),
                                snippet: clip(&msg.text, 90),
                                msg_id: Some(key.to_string()),
                            }));
                    }

                    let copy_key = format!("asst_copy:{key}");
                    let just_copied = state
                        .copied_feedback
                        .as_ref()
                        .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
                    let (c_ic, c_tip, c_col) = if just_copied {
                        (palette::GlyphIcon::Check, "Copied", palette::GREEN_TEXT)
                    } else {
                        (
                            palette::GlyphIcon::Copy,
                            "Copy response",
                            palette::TEXT_MUTED,
                        )
                    };
                    if palette::ghost_icon_button(ui, c_ic, c_col, c_tip).clicked() {
                        ui.ctx().copy_text(msg.text.clone());
                        state.copied_feedback = Some((copy_key, Instant::now()));
                    }
                    if let Some((_, prompt)) = state.retry_for.filter(|(id, _)| *id == msg.id) {
                        if palette::ghost_icon_button(
                            ui,
                            palette::GlyphIcon::Retry,
                            palette::TEXT_MUTED,
                            "Retry: run the prompt again",
                        )
                        .clicked()
                        {
                            state.pending_actions.push(StreamAction::Resend {
                                rewind_to: prompt,
                                message: None,
                            });
                        }
                    }

                    for part in assistant_footer_parts(msg) {
                        palette::paint_footer_dot(ui);
                        ui.label(
                            RichText::new(part)
                                .font(FontId::proportional(11.5))
                                .color(palette::TEXT_MUTED),
                        );
                    }
                });
            }
        }
    });
    if let Some(action) = bubble_pick {
        apply_bubble_action(ui, state, key, msg, BubbleKind::Assistant, action);
    }
}

/// Run fields behind the active turn's status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRun {
    pub state: RunState,
    pub substate: Option<RunSubstate>,
    pub used: u32,
    pub budget: u32,
    pub nudge: u32,
    /// What the run is paused on; only set while pausing or paused.
    pub pause: Option<LivePause>,
}

/// The pause behind a paused run, reduced to what one status line can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePause {
    pub reason: PauseReason,
    pub boundary: PauseBoundary,
    pub tool: Option<String>,
    /// Gated write target such as `0x1000 +4 B`, else the host's one-line call summary.
    pub target: Option<String>,
}

const STATUS_DETAIL_MAX: usize = 60;

fn running_step(msg: &ChatMessage) -> Option<&ChatToolStep> {
    msg.tool_steps
        .iter()
        .rev()
        .find(|s| s.status.as_deref() == Some("running") && !s.name.is_empty())
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(3)).collect();
        format!("{}...", head.trim_end())
    }
}

/// Tool-less closer that promises more work (`I'll investigate`, `I'll fix`, and the
/// `I will` / `Let me` forms). A second paragraph, a fenced block, or a long writeup is
/// the answer, so it stays on screen.
pub fn promise_closer_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains("```") || trimmed.contains("\n\n") {
        return false;
    }
    if trimmed.chars().count() > 280 {
        return false;
    }
    let line = trimmed
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .replace('\u{2019}', "'");
    let line = line.trim_start_matches(['*', '_', '#', '-', '>', ' ', '"']);
    let lower = line.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("i'll ")
        .or_else(|| lower.strip_prefix("i will "))
        .or_else(|| lower.strip_prefix("let me "));
    let Some(rest) = rest else {
        return false;
    };
    let verb = rest.split_whitespace().next().unwrap_or("");
    let verb = verb.trim_end_matches(['.', ',', '!', ':', ';', '?']);
    matches!(verb, "investigate" | "investigating" | "fix" | "fixing")
}

/// Assistant text that must not read as the end of a turn the host is still running.
fn is_open_promise(msg: &ChatMessage) -> bool {
    if msg.role != "assistant" || !promise_closer_text(&msg.text) {
        return false;
    }
    !matches!(
        msg.status.as_deref(),
        Some("stopped" | "error" | "segment" | "steer" | "steer_undelivered" | "review" | "system")
    )
}

/// A "Needs you" pause held on a terminal prompt: the Terminal tab is where to answer it.
fn is_terminal_prompt(p: &LivePause) -> bool {
    p.reason == PauseReason::NeedsYou
        && matches!(p.tool.as_deref(), Some("terminal" | "terminal_input"))
}

/// Host placeholder text to show when there is no live run state. Host turn shells (including
/// the older `Running model tool loop against control` copy) and a tool-less promise closer
/// read as a neutral `Working...`.
pub fn placeholder_fallback(text: &str) -> &str {
    if text.starts_with("Running model")
        || text.starts_with("Running stub")
        || promise_closer_text(text)
    {
        "Working..."
    } else {
        text
    }
}

/// Extract a JSON string value for `key` from `raw`, working even when `raw` is a truncated
/// JSON preview (e.g. a long `workspace_patch` payload cut mid-string).
pub(crate) fn extract_json_str_field(raw: &str, key: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
        return None;
    }
    // Truncated JSON fallback: scan for `"key"` followed by `:` and a JSON string literal.
    let needle = format!("\"{key}\"");
    let mut rest = trimmed;
    while let Some(pos) = rest.find(&needle) {
        let after_key = rest[pos + needle.len()..].trim_start();
        let Some(after_colon) = after_key.strip_prefix(':') else {
            rest = &rest[pos + needle.len()..];
            continue;
        };
        let after_colon = after_colon.trim_start();
        let mut chars = after_colon.strip_prefix('"').map(str::chars)?;
        let mut out = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(esc) = chars.next() {
                        match esc {
                            'n' => out.push(' '),
                            't' => out.push(' '),
                            'r' => {}
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            other => out.push(other),
                        }
                    }
                }
                '"' => break,
                other => out.push(other),
            }
        }
        let clean = out.trim();
        if !clean.is_empty() {
            return Some(clean.to_string());
        }
        return None;
    }
    None
}

fn short_path_basename(path: &str) -> &str {
    let clean = path.trim().trim_end_matches(['/', '\\']);
    clean.rsplit(['/', '\\']).next().unwrap_or(clean)
}

fn looks_like_raw_json(s: &str) -> bool {
    let t = s.trim();
    t.starts_with('{') || t.starts_with('[')
}

/// Concise, human-readable pill status for a tool name alone (used when no argument details
/// are available, such as delegated worker cards).
pub fn humanize_tool_name(name: &str) -> String {
    match name {
        "workspace_patch" => "Patching file...".into(),
        "workspace_write" => "Writing file...".into(),
        "workspace_read" => "Reading file...".into(),
        "workspace_list" => "Listing workspace...".into(),
        "exec_test" => "Running tests...".into(),
        "exec_build" => "Building project...".into(),
        "run_binary" => "Running binary...".into(),
        "terminal" => "Running command...".into(),
        "launch" => "Launching target...".into(),
        "attach" => "Attaching to target...".into(),
        "continue" => "Continuing target...".into(),
        "step" | "step_over" => "Stepping target...".into(),
        "stop" => "Stopping target...".into(),
        "detach" => "Detaching target...".into(),
        "reset" => "Resetting target...".into(),
        "set_breakpoint" => "Setting breakpoint...".into(),
        "remove_breakpoint" => "Removing breakpoint...".into(),
        "read_memory" => "Reading memory...".into(),
        "write_memory" => "Patching memory...".into(),
        "get_regs" => "Inspecting registers...".into(),
        "set_regs" => "Updating registers...".into(),
        "maps" => "Inspecting memory maps...".into(),
        "evaluate" => "Evaluating expression...".into(),
        "snapshot_ir" | "snapshot_ir_delta" => "Inspecting IR graph...".into(),
        "project" => "Projecting review...".into(),
        "apply_constraint" => "Recording constraint...".into(),
        "record_test" => "Recording test result...".into(),
        "record_trace" => "Recording trace...".into(),
        "github_read" => "Reading GitHub...".into(),
        "web_fetch" => "Fetching web page...".into(),
        "facts_read" => "Reading guidelines...".into(),
        "spawn_agent" => "Spawning agent...".into(),
        "wait_agents" => "Waiting for agents...".into(),
        "cancel_agent" => "Canceling agent...".into(),
        other => format!("Running {other}..."),
    }
}

/// Concise, human-readable pill status for an active tool step (e.g.
/// `Patching settings_modal.rs...`, `Running tests (chat::)...`). Never dumps raw JSON
/// arguments into the pill.
pub fn humanize_tool_step(step: &ChatToolStep) -> String {
    let raw = step.args_preview.as_deref().unwrap_or("");
    let arg = |k: &str| extract_json_str_field(raw, k);
    let summary = step
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !looks_like_raw_json(s));

    let label = match step.name.as_str() {
        "workspace_patch" => match arg("path") {
            Some(p) => format!("Patching {}", short_path_basename(&p)),
            None => "Patching file".into(),
        },
        "workspace_write" => match arg("path") {
            Some(p) => format!("Writing {}", short_path_basename(&p)),
            None => "Writing file".into(),
        },
        "workspace_read" => match arg("path") {
            Some(p) => format!("Reading {}", short_path_basename(&p)),
            None => "Reading file".into(),
        },
        "workspace_list" => match arg("path").filter(|p| p != "." && p != "./") {
            Some(p) => format!("Listing {}", short_path_basename(&p)),
            None => "Listing workspace".into(),
        },
        "exec_test" => {
            let kind = arg("kind");
            let pkg = arg("package");
            let filter = arg("filter");
            match kind.as_deref() {
                Some("fmt") => "Checking formatting".into(),
                Some("clippy") => match pkg {
                    Some(p) => format!("Running clippy ({p})"),
                    None => "Running clippy".into(),
                },
                Some("check") => match pkg {
                    Some(p) => format!("Checking {p}"),
                    None => "Checking build".into(),
                },
                _ => match (filter, pkg) {
                    (Some(f), _) => format!("Running tests ({})", clip(&f, 26)),
                    (None, Some(p)) => format!("Running {p} tests"),
                    (None, None) => match summary {
                        Some(s) => format!("Running {}", clip(s, 32)),
                        None => "Running tests".into(),
                    },
                },
            }
        }
        "exec_build" => match arg("package").or_else(|| arg("source")) {
            Some(target) => format!("Building {}", short_path_basename(&target)),
            None => "Building project".into(),
        },
        "run_binary" => match arg("path") {
            Some(p) => format!("Running {}", short_path_basename(&p)),
            None => "Running binary".into(),
        },
        "terminal" => match arg("command") {
            Some(cmd) => {
                let first = cmd
                    .split("&&")
                    .next()
                    .and_then(|s| s.split('|').next())
                    .and_then(|s| s.split(';').next())
                    .unwrap_or(&cmd)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if first.is_empty() {
                    "Running command".into()
                } else {
                    format!("Running {}", clip(&first, 30))
                }
            }
            None => match summary {
                Some(s) => format!("Running {}", clip(s, 30)),
                None => "Running command".into(),
            },
        },
        "launch" => match arg("binary") {
            Some(b) => format!("Launching {}", short_path_basename(&b)),
            None => "Launching target".into(),
        },
        "evaluate" => match arg("expr") {
            Some(e) => format!("Evaluating {}", clip(&e, 26)),
            None => "Evaluating expression".into(),
        },
        "spawn_agent" => match arg("role") {
            Some(r) => format!("Spawning {r} agent"),
            None => "Spawning agent".into(),
        },
        other => match summary {
            Some(s) => format!("Running {other}: {}", clip(s, 32)),
            None => return humanize_tool_name(other),
        },
    };
    format!("{label}...")
}

/// What the active turn is doing right now, rendered inside the live flame capsule pill
/// (elapsed duration is rendered separately by `working::paint_working_pill` as secondary
/// metadata on the right). Returns `None` once the run is no longer in a turn.
pub fn live_status_line(
    run: &LiveRun,
    msg: &ChatMessage,
    _elapsed: Option<Duration>,
) -> Option<String> {
    let running_tool = || running_step(msg).map(humanize_tool_step);
    let paused = |p: &LivePause| {
        let call = [p.tool.as_deref(), p.target.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let call = clip(&call, STATUS_DETAIL_MAX);
        match (p.reason, p.boundary) {
            (PauseReason::MutationGate, _) if call.is_empty() => {
                "Waiting for your approval...".to_string()
            }
            (PauseReason::MutationGate, _) => format!("Waiting for your approval: {call}..."),
            (PauseReason::Proposal, _) => "Waiting for your review...".to_string(),
            (PauseReason::NeedsYou, _) => {
                "Needs you: answer the prompt in the Terminal tab...".to_string()
            }
            (_, PauseBoundary::RoundEnd) => "Paused at round end...".to_string(),
            (_, b) => match p.tool.as_deref() {
                Some(tool) => format!("Paused {} {tool}...", b.prefix()),
                None => "Paused...".to_string(),
            },
        }
    };
    let label = match (run.state, run.substate) {
        (RunState::Pausing, _) => "Pausing...".to_string(),
        (RunState::Paused, _) => run
            .pause
            .as_ref()
            .map_or_else(|| "Paused...".into(), paused),
        (RunState::Stopping, _) => "Stopping...".to_string(),
        (RunState::Running, Some(RunSubstate::WaitingModel)) => "Thinking...".to_string(),
        (RunState::Running, Some(RunSubstate::WaitingTool)) => {
            running_tool().unwrap_or_else(|| "Running tools...".into())
        }
        (RunState::Running, Some(RunSubstate::Interrupting)) => "Interrupting target...".into(),
        (RunState::Running, Some(RunSubstate::Starting)) => "Starting turn...".into(),
        (RunState::Running, _) => running_tool().unwrap_or_else(|| "Working...".into()),
        (RunState::Idle | RunState::AwaitingReview | RunState::Error, _) => return None,
    };
    Some(label)
}

/// Formats optional assistant footer metadata (`rounds`, `duration_ms`, token `usage`).
/// Individual metadata tokens for an assistant turn footer (`2 rounds`, `12.4s`, `19.2k tok`).
pub fn assistant_footer_parts(msg: &ChatMessage) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(rounds) = msg.rounds.filter(|&r| r > 0) {
        let noun = if rounds == 1 { "round" } else { "rounds" };
        parts.push(format!("{rounds} {noun}"));
    }
    if let Some(ms) = msg.duration_ms.filter(|&m| m > 0) {
        parts.push(palette::format_compact_duration(ms));
    }
    if let Some(u) = msg.usage.filter(|u| u.total_tokens > 0) {
        parts.push(palette::format_compact_tokens(u.total_tokens));
    }
    parts
}

/// Formats optional assistant footer metadata (`rounds`, `duration_ms`, token `usage`).
#[allow(dead_code)]
pub fn assistant_footer_meta(msg: &ChatMessage) -> Option<String> {
    let parts = assistant_footer_parts(msg);
    (!parts.is_empty()).then(|| parts.join(" | "))
}

/// Collapsible Flat Obsidian-Neon Agent Run Cards for delegated worker agents.
fn render_delegations(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    delegations: &[crate::transport::AgentRunSummary],
    expanded: &mut HashSet<String>,
    actions: &mut Vec<StreamAction>,
) {
    for d in delegations {
        let card_key = format!("deleg:{msg_key}:{}", d.agent_id);
        let is_open = expanded.contains(&card_key);
        let dot_color = match d.status.as_str() {
            "running" | "waiting_gate" => palette::AMBER_TEXT,
            "completed" => palette::GREEN_TEXT,
            "failed" => palette::ROSE_TEXT,
            _ => palette::DOT_IDLE,
        };
        let fill = if d.holds_debugger_lease {
            palette::VIOLET_TINT
        } else {
            palette::SURFACE_1
        };
        egui::Frame::NONE
            .fill(fill)
            .stroke(Stroke::NONE)
            .corner_radius(palette::R_CARD)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let hdr = ui
                    .horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        let (dot_r, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                        palette::paint_status_dot(ui.painter(), dot_r.center(), 3.5, dot_color);
                        ui.label(
                            RichText::new(&d.agent_id)
                                .size(12.2)
                                .strong()
                                .color(palette::TEXT_HEADING),
                        );
                        Frame::NONE
                            .fill(palette::SURFACE_2)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(&d.role)
                                        .monospace()
                                        .size(10.5)
                                        .color(palette::TEXT_MUTED),
                                );
                            });
                        if d.holds_debugger_lease {
                            egui::Frame::NONE
                                .fill(palette::TEAL_TINT)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("DBG")
                                            .monospace()
                                            .size(9.5)
                                            .strong()
                                            .color(palette::TEAL_TEXT),
                                    );
                                });
                        }
                        if d.rounds_budget > 0 {
                            ui.label(
                                RichText::new(format!("{}/{}", d.rounds_used, d.rounds_budget))
                                    .size(10.5)
                                    .monospace()
                                    .color(palette::TEXT_MUTED),
                            );
                        }
                        if let Some(tool) = d.active_tool.as_deref() {
                            ui.label(
                                RichText::new(tool)
                                    .size(11.0)
                                    .monospace()
                                    .color(palette::TEAL_TEXT),
                            );
                        }
                    })
                    .response
                    .interact(Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                if hdr.clicked() {
                    if is_open {
                        expanded.remove(&card_key);
                    } else {
                        expanded.insert(card_key.clone());
                    }
                }
                if !d.task_summary.is_empty() && !is_open {
                    ui.add_space(3.0);
                    ui.add(
                        Label::new(
                            RichText::new(&d.task_summary)
                                .size(11.5)
                                .color(palette::TEXT_MUTED),
                        )
                        .truncate(),
                    );
                }
                if is_open {
                    ui.add_space(6.0);
                    if !d.task_summary.is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(format!("Task: {}", d.task_summary))
                                    .size(11.5)
                                    .color(palette::TEXT_MUTED),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(summary) = d.summary.as_deref().filter(|s| !s.is_empty()) {
                        ui.add(
                            Label::new(
                                RichText::new(summary)
                                    .size(12.0)
                                    .color(palette::TEXT_PRIMARY),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(err) = d.error.as_deref().filter(|s| !s.is_empty()) {
                        ui.add(
                            Label::new(RichText::new(err).size(12.0).color(palette::ROSE_TEXT))
                                .wrap(),
                        );
                    }
                    if !d.touched_files.is_empty() || !d.evidence_node_ids.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "files: {} · evidence: {}",
                                d.touched_files.len(),
                                d.evidence_node_ids.len()
                            ))
                            .size(10.5)
                            .monospace()
                            .color(palette::TEXT_MUTED),
                        );
                    }
                }
                ui.add_space(4.0);
                if crate::widgets::themed_ghost_button(ui, t, "Open chat", true)
                    .on_hover_text(format!("Show {}'s own chat", d.agent_id))
                    .clicked()
                {
                    actions.push(StreamAction::OpenAgentTab(d.agent_id.clone()));
                }
            });
    }
}

/// Floating `Live` / `Jump to latest` pill anchored bottom-right inside the stream (clear of the Turn Rail).
/// A transcript key (#271).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptKey {
    PageUp,
    PageDown,
    /// Ctrl+Home: the first message.
    Top,
    /// Ctrl+End: the latest output, pinned (like the Live pill).
    Latest,
    /// Alt+Up (-1) / Alt+Down (+1): previous / next prompt on the turn rail.
    Turn(i32),
}

/// Consumes this frame's transcript key, if any. PageUp / PageDown and Alt+Up / Alt+Down
/// work while typing (the composer has no use for them); Ctrl+Home / Ctrl+End only when no
/// text field has focus, since a text field moves its caret with them.
pub fn transcript_key(ctx: &egui::Context) -> Option<TranscriptKey> {
    use egui::{Key, Modifiers};
    if crate::shortcuts::is_modal_open(ctx) {
        return None;
    }
    let typing = crate::shortcuts::text_input_focused(ctx);
    ctx.input_mut(|i| {
        if i.consume_key(Modifiers::NONE, Key::PageUp) {
            Some(TranscriptKey::PageUp)
        } else if i.consume_key(Modifiers::NONE, Key::PageDown) {
            Some(TranscriptKey::PageDown)
        } else if i.consume_key(Modifiers::ALT, Key::ArrowUp) {
            Some(TranscriptKey::Turn(-1))
        } else if i.consume_key(Modifiers::ALT, Key::ArrowDown) {
            Some(TranscriptKey::Turn(1))
        } else if !typing && i.consume_key(Modifiers::COMMAND, Key::Home) {
            Some(TranscriptKey::Top)
        } else if !typing && i.consume_key(Modifiers::COMMAND, Key::End) {
            Some(TranscriptKey::Latest)
        } else {
            None
        }
    })
}

/// Applies a page or end key to the scroll state, from last frame's geometry. PageDown that
/// reaches the end pins to the bottom, so streaming output keeps following.
pub fn apply_transcript_key(state: &mut StreamState, key: TranscriptKey) {
    let page = (state.last_viewport_h * 0.9).max(40.0);
    let max = state.max_offset();
    match key {
        TranscriptKey::PageUp => {
            state.pending_scroll_y = Some((state.last_offset - page).max(0.0));
            state.pin_to_bottom = false;
        }
        TranscriptKey::PageDown if state.last_offset + page >= max - 1.0 => state.request_jump(),
        TranscriptKey::PageDown => {
            state.pending_scroll_y = Some(state.last_offset + page);
            state.pin_to_bottom = false;
        }
        TranscriptKey::Top => {
            state.pending_scroll_y = Some(0.0);
            state.pin_to_bottom = false;
        }
        TranscriptKey::Latest => state.request_jump(),
        TranscriptKey::Turn(_) => {}
    }
    state.selection_popover.dismiss();
}

fn jump_pill(ui: &mut Ui, _t: &Tokens, stream: Rect, new_output: bool) -> bool {
    let label = if new_output { "Live" } else { "Jump to latest" };
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(11.5),
        palette::VIOLET_TEXT,
    );
    let dot_slot = if new_output { 12.0 } else { 0.0 };
    let arrow_slot = 14.0;
    let w = galley.size().x + dot_slot + arrow_slot + 22.0;
    let rect = Rect::from_min_size(
        egui::pos2(
            (stream.right() - w - 12.0).max(stream.left() + 8.0),
            stream.bottom() - 14.0 - PILL_H,
        ),
        Vec2::new(w, PILL_H),
    );
    let resp = ui
        .interact(rect, ui.id().with("agents_jump_latest"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let fill = if resp.hovered() {
        palette::VIOLET_TINT_HI
    } else {
        palette::SURFACE_2
    };
    let fg = palette::VIOLET_TEXT;
    let p = ui.painter();
    palette::paint_soft_shadow(p, rect, palette::R_PILL);
    p.rect_filled(rect, palette::R_PILL, fill);
    let mut tx = rect.left() + 11.0;
    if new_output {
        let reduced = crate::motion::reduce_motion();
        let alpha = if reduced {
            255
        } else {
            let now_t = ui.ctx().input(|i| i.time as f32);
            ui.ctx().request_repaint_after(crate::motion::PULSE_REPAINT);
            ((0.6 + 0.4 * (now_t * 4.5).sin()) * 255.0) as u8
        };
        p.circle_filled(
            egui::pos2(tx + 3.5, rect.center().y),
            3.5,
            Color32::from_rgba_unmultiplied(
                palette::AMBER_TEXT.r(),
                palette::AMBER_TEXT.g(),
                palette::AMBER_TEXT.b(),
                alpha,
            ),
        );
        tx += 12.0;
    }
    palette::paint_glyph_icon(
        p,
        egui::pos2(tx + 4.5, rect.center().y),
        palette::GlyphIcon::ScrollDown,
        fg,
    );
    tx += arrow_slot;
    p.galley(
        egui::pos2(tx, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::client::{ChatToolStep, ThinkingSegment, TokenUsage};
    use crate::transport::{MemoryPreview, PauseInfo};

    fn live(state: RunState, substate: Option<RunSubstate>, used: u32, nudge: u32) -> LiveRun {
        LiveRun {
            state,
            substate,
            used,
            budget: 8,
            nudge,
            pause: None,
        }
    }

    fn running_placeholder(steps: &[(&str, &str)]) -> ChatMessage {
        let mut msg = ChatMessage::local("assistant", "Running model turn...");
        msg.status = Some("running".into());
        msg.tool_steps = steps
            .iter()
            .map(|(name, status)| ChatToolStep {
                name: (*name).into(),
                status: Some((*status).into()),
                ..Default::default()
            })
            .collect();
        msg
    }

    #[test]
    fn live_status_line_names_the_running_tool_and_round() {
        let msg = running_placeholder(&[("workspace_patch", "ok"), ("exec_test", "running")]);
        let run = |sub, used, nudge| live(RunState::Running, sub, used, nudge);
        let line = |r: &LiveRun, m: &ChatMessage| live_status_line(r, m, None);
        assert_eq!(
            line(&run(Some(RunSubstate::WaitingTool), 12, 4), &msg).as_deref(),
            Some("Running tests...")
        );
        assert_eq!(
            line(&run(Some(RunSubstate::WaitingModel), 5, 0), &msg).as_deref(),
            Some("Thinking...")
        );
        assert_eq!(
            line(&run(Some(RunSubstate::Starting), 0, 0), &msg).as_deref(),
            Some("Starting turn...")
        );
        let idle_tools = running_placeholder(&[("exec_test", "ok")]);
        assert_eq!(
            line(&run(Some(RunSubstate::WaitingTool), 3, 0), &idle_tools).as_deref(),
            Some("Running tools...")
        );
        assert_eq!(
            line(&run(None, 3, 0), &idle_tools).as_deref(),
            Some("Working...")
        );
        assert_eq!(
            line(&live(RunState::Paused, None, 2, 0), &msg).as_deref(),
            Some("Paused...")
        );
        for done in [RunState::Idle, RunState::AwaitingReview, RunState::Error] {
            assert_eq!(line(&live(done, None, 9, 1), &msg), None, "{done:?}");
        }
        assert!(line(&run(Some(RunSubstate::WaitingTool), 12, 4), &msg)
            .unwrap()
            .is_ascii());
    }

    #[test]
    fn live_status_line_humanizes_tools_without_dumping_raw_json() {
        let wait = live(RunState::Running, Some(RunSubstate::WaitingTool), 4, 0);

        // exec_test with JSON args renders concise filter summary instead of raw JSON.
        let mut msg = running_placeholder(&[("exec_test", "running")]);
        msg.tool_steps[0].args_preview =
            Some(r#"{"filter":"chat::","kind":"test","package":"petard-ui"}"#.into());
        let status = live_status_line(&wait, &msg, Some(Duration::from_millis(6400))).unwrap();
        assert_eq!(status, "Running tests (chat::)...");
        assert!(!status.contains('{'), "must not dump raw JSON: {status}");

        // workspace_patch with truncated JSON still extracts basename cleanly.
        let mut patch_msg = running_placeholder(&[("workspace_patch", "running")]);
        patch_msg.tool_steps[0].args_preview = Some(
            r#"{"path":"crates/ui/src/settings_modal.rs","old_string":"very long truncated"#.into(),
        );
        assert_eq!(
            live_status_line(&wait, &patch_msg, None).as_deref(),
            Some("Patching settings_modal.rs...")
        );

        // workspace_read / workspace_write / terminal / clippy / fmt.
        let mut read_msg = running_placeholder(&[("workspace_read", "running")]);
        read_msg.tool_steps[0].args_preview =
            Some(r#"{"path":"crates/ui/src/chat/flame.rs","start_line":1}"#.into());
        assert_eq!(
            live_status_line(&wait, &read_msg, None).as_deref(),
            Some("Reading flame.rs...")
        );

        let mut clippy_msg = running_placeholder(&[("exec_test", "running")]);
        clippy_msg.tool_steps[0].args_preview =
            Some(r#"{"kind":"clippy","package":"petard-ui"}"#.into());
        assert_eq!(
            live_status_line(&wait, &clippy_msg, None).as_deref(),
            Some("Running clippy (petard-ui)...")
        );

        let mut term_msg = running_placeholder(&[("terminal", "running")]);
        term_msg.tool_steps[0].args_preview =
            Some(r#"{"command":"git status -s && git diff --stat"}"#.into());
        assert_eq!(
            live_status_line(&wait, &term_msg, None).as_deref(),
            Some("Running git status -s...")
        );

        // Unknown tool with raw JSON args never leaks `{...}` into the pill.
        let mut custom_msg = running_placeholder(&[("custom_probe", "running")]);
        custom_msg.tool_steps[0].args_preview = Some(r#"{"raw_key":"raw_val"}"#.into());
        let custom = live_status_line(&wait, &custom_msg, None).unwrap();
        assert_eq!(custom, "Running custom_probe...");
        assert!(!custom.contains('{'));

        // Long summary is clipped cleanly.
        let mut long_msg = running_placeholder(&[("exec_test", "running")]);
        long_msg.tool_steps[0].summary = Some(format!("cargo test {}", "x".repeat(200)));
        let clipped = live_status_line(&wait, &long_msg, None).unwrap();
        assert!(clipped.starts_with("Running cargo test xxx"), "{clipped}");
        assert!(clipped.len() < 60, "{clipped}");

        let model = live(RunState::Running, Some(RunSubstate::WaitingModel), 5, 0);
        assert_eq!(
            live_status_line(&model, &msg, Some(Duration::from_secs(12))).as_deref(),
            Some("Thinking...")
        );
        let paused = live(RunState::Paused, None, 5, 0);
        assert_eq!(
            live_status_line(&paused, &msg, Some(Duration::from_secs(40))).as_deref(),
            Some("Paused...")
        );
    }

    /// #982: a run that waits on a terminal prompt offers a button that opens the Terminal.
    #[test]
    fn a_terminal_prompt_pause_offers_open_terminal() {
        let ctx = egui::Context::default();
        let msgs = vec![
            ChatMessage::local("user", "build it"),
            running_placeholder(&[("terminal", "running")]),
        ];
        let mut state = StreamState::default();
        state.sync_live_run(Some(&RunSnapshot {
            state: RunState::Paused,
            pause: Some(PauseInfo {
                reason: PauseReason::NeedsYou,
                boundary: PauseBoundary::Pre,
                tool: Some("terminal".into()),
                class: None,
                intrusive: false,
                summary: "sudo make install".into(),
                args_detail: None,
                memory_preview: None,
            }),
            ..Default::default()
        }));
        stream_frame(&ctx, &msgs, &mut state, vec![]);
        let (texts, _) = stream_frame(&ctx, &msgs, &mut state, vec![]);
        let button = at(&texts, "Open Terminal").expect("an Open Terminal button");
        for events in click(button, egui::PointerButton::Primary) {
            stream_frame(&ctx, &msgs, &mut state, events);
        }
        assert!(
            state
                .take_pending_actions()
                .iter()
                .any(|a| matches!(a, StreamAction::OpenTerminal)),
            "the click asks the page to open the Terminal tab"
        );
    }

    /// #982 (tester): a "Needs you" pause that is not a terminal prompt offers no Open
    /// Terminal button.
    #[test]
    fn only_a_terminal_prompt_offers_open_terminal() {
        let ctx = egui::Context::default();
        let msgs = vec![
            ChatMessage::local("user", "go"),
            running_placeholder(&[("write_memory", "running")]),
        ];
        for tool in [None, Some("write_memory"), Some("ask_user")] {
            let mut state = StreamState::default();
            state.sync_live_run(Some(&RunSnapshot {
                state: RunState::Paused,
                pause: Some(PauseInfo {
                    reason: PauseReason::NeedsYou,
                    boundary: PauseBoundary::Post,
                    tool: tool.map(str::to_string),
                    class: None,
                    intrusive: false,
                    summary: "waiting".into(),
                    args_detail: None,
                    memory_preview: None,
                }),
                ..Default::default()
            }));
            stream_frame(&ctx, &msgs, &mut state, vec![]);
            let (texts, _) = stream_frame(&ctx, &msgs, &mut state, vec![]);
            assert!(at(&texts, "Open Terminal").is_none(), "{tool:?}");
        }
    }

    #[test]
    fn live_status_line_shows_gate_and_step_pause_context() {
        let msg = running_placeholder(&[("write_memory", "gated")]);
        let mut snap = RunSnapshot {
            state: RunState::Paused,
            pause: Some(PauseInfo {
                reason: PauseReason::MutationGate,
                boundary: PauseBoundary::Pre,
                tool: Some("write_memory".into()),
                class: None,
                intrusive: true,
                summary: "write 4 bytes".into(),
                args_detail: None,
                memory_preview: Some(MemoryPreview {
                    addr: 0x1000,
                    len: 4,
                    ..Default::default()
                }),
            }),
            ..Default::default()
        };
        snap.rounds.used = 3;
        let mut state = StreamState::default();
        let line = |state: &StreamState| {
            live_status_line(state.live_run.as_ref().unwrap(), &msg, None).unwrap()
        };
        state.sync_live_run(Some(&snap));
        assert_eq!(
            line(&state),
            "Waiting for your approval: write_memory 0x1000 +4 B..."
        );

        let pause = snap.pause.as_mut().unwrap();
        pause.memory_preview = None;
        pause.tool = Some("set_regs".into());
        pause.summary = "  rip =\n 0x401000 ".into();
        state.sync_live_run(Some(&snap));
        assert_eq!(
            line(&state),
            "Waiting for your approval: set_regs rip = 0x401000..."
        );

        let pause = snap.pause.as_mut().unwrap();
        pause.reason = PauseReason::Step;
        pause.boundary = PauseBoundary::Post;
        pause.tool = Some("exec_test".into());
        state.sync_live_run(Some(&snap));
        assert_eq!(line(&state), "Paused after exec_test...");

        snap.pause.as_mut().unwrap().boundary = PauseBoundary::RoundEnd;
        state.sync_live_run(Some(&snap));
        assert_eq!(line(&state), "Paused at round end...");

        snap.pause.as_mut().unwrap().reason = PauseReason::Proposal;
        state.sync_live_run(Some(&snap));
        assert_eq!(line(&state), "Waiting for your review...");

        snap.state = RunState::Running;
        state.sync_live_run(Some(&snap));
        assert_eq!(state.live_run.as_ref().unwrap().pause, None);
    }

    #[test]
    fn placeholder_fallback_hides_host_turn_shells() {
        for old in [
            "Running model turn...",
            "Running stub turn...",
            "Running model tool loop against control\u{2026}",
            "Running stub host turn (launch / get_regs / project)...",
        ] {
            assert_eq!(placeholder_fallback(old), "Working...", "{old}");
        }
        assert_eq!(placeholder_fallback("Sending..."), "Sending...");
        assert_eq!(
            placeholder_fallback("I'll investigate the crash."),
            "Working..."
        );
    }

    #[test]
    fn promise_closer_text_is_the_tool_less_investigate_or_fix_line() {
        assert!(promise_closer_text("I'll investigate the crash."));
        assert!(promise_closer_text("I'll fix the null check in decode."));
        assert!(promise_closer_text("I will investigate the decoder next."));
        assert!(promise_closer_text("Let me fix the clamp."));
        assert!(promise_closer_text("I\u{2019}ll investigate the window."));
        assert!(!promise_closer_text("Fixed the clamp in decode."));
        assert!(!promise_closer_text("I'll summarize the result."));
        assert!(!promise_closer_text(
            "I'll investigate the crash.\n\nThe floor sat above the ceiling."
        ));
        let long = format!("I'll investigate the crash. {}", "x".repeat(280));
        assert!(!promise_closer_text(&long));
        assert!(!promise_closer_text(""));
    }

    /// Content height of the transcript after rendering `msgs` for a couple of frames.
    fn content_height(msgs: &[ChatMessage], state: &mut StreamState, time: f64) -> f32 {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        for frame in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(time + frame as f64 * 0.016),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 2000.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                },
            );
        }
        state.last_content_h
    }

    #[test]
    fn live_turn_height_is_steady_across_frames_when_nothing_changes() {
        let user = ChatMessage::local("user", "run the tests");
        let mut running = ChatMessage::local("assistant", "Running model...");
        running.status = Some("running".into());
        let msgs = [user, running];
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let mut heights = Vec::new();
        for frame in 0..60 {
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(frame as f64 * 0.016),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 800.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            &mut state,
                        );
                    });
                },
            );
            heights.push(state.last_content_h);
        }
        let settled = heights[5];
        let last = *heights.last().unwrap();
        assert!(
            (last - settled).abs() < 0.5,
            "a live turn must not keep growing frame after frame: {settled} -> {last}"
        );
    }

    #[test]
    fn live_turn_never_gets_shorter_while_it_streams_and_reveals() {
        let user = ChatMessage::local("user", "why does the layout jump?");
        let mut running = ChatMessage::local("assistant", "Running model...");
        running.status = Some("running".into());
        running.thinking = vec![crate::chat::client::ThinkingSegment {
            round: 1,
            text: "Reading the stream and timeline layout code to see what changes height. "
                .repeat(8),
            duration_ms: Some(2_000),
        }];
        let mut state = StreamState::default();
        let live_h = content_height(&[user.clone(), running.clone()], &mut state, 1.0);

        // The same turn becomes final with a short answer that starts revealing word by word;
        // the long round collapses in the same frame.
        let mut done = running.clone();
        done.status = Some("final".into());
        done.text = "Fixed: the live round now keeps a fixed height while it streams.".into();
        let revealing_h = content_height(&[user, done], &mut state, 1.1);
        assert!(
            revealing_h + 0.5 >= live_h,
            "transcript shrank while the turn was still revealing: {live_h} -> {revealing_h}"
        );
    }

    #[test]
    fn live_turn_floor_holds_a_brief_dip_then_eases_the_slack_out() {
        let mut f = LiveTurnFloor::new("turn:1".into(), 0.0, 0.0);
        assert!(!f.update(600.0, 0.0));
        // Content drops (a tall group collapses): the height is held at first...
        let mut t = 0.0;
        while t < LIVE_FLOOR_HOLD_S - 0.05 {
            t += 0.016;
            assert!(f.update(200.0, t));
            assert_eq!(f.h, 600.0, "a brief dip must be held at t={t}");
        }
        // ...then released smoothly (no single-frame snap) down to the content.
        let mut prev = f.h;
        let mut max_step = 0.0_f32;
        for _ in 0..120 {
            t += 0.016;
            f.update(200.0, t);
            max_step = max_step.max(prev - f.h);
            prev = f.h;
        }
        assert_eq!(f.h, 200.0, "lasting slack must be released");
        assert!(max_step < 100.0, "release must ease, not snap: {max_step}");
        // Growth is taken at once and resets the hold.
        assert!(!f.update(700.0, t + 0.016));
        assert_eq!(f.h, 700.0);
        assert_eq!(f.slack_since, None);
    }

    fn running_turn_with_steps(status: &str) -> [ChatMessage; 2] {
        let user = ChatMessage::local("user", "read the files");
        let mut running = ChatMessage::local("assistant", "Running model...");
        running.status = Some("running".into());
        running.tool_steps = (0..14)
            .map(|n| ChatToolStep {
                name: format!("workspace_read_{n}"),
                status: Some(status.into()),
                ..Default::default()
            })
            .collect();
        [user, running]
    }

    #[test]
    fn running_tool_batch_does_not_expand_the_live_turn() {
        // Auto-opening the group while a batch ran grew the turn by a row per step and snapped
        // it shut when the batch finished.
        let running_h = content_height(
            &running_turn_with_steps("running"),
            &mut StreamState::default(),
            1.0,
        );
        let done_h = content_height(
            &running_turn_with_steps("ok"),
            &mut StreamState::default(),
            1.0,
        );
        assert!(
            (running_h - done_h).abs() < 1.0,
            "a running batch changed the turn height: {running_h} vs {done_h}"
        );
    }

    #[test]
    fn live_turn_does_not_keep_blank_space_after_it_gets_shorter() {
        let msgs = running_turn_with_steps("ok");
        let mut state = StreamState::default();
        // The user opens the tool group mid-stream, then closes it again.
        state.expanded_groups.insert("tools:idx:1".into());
        let tall_h = content_height(&msgs, &mut state, 1.0);
        state.expanded_groups.clear();
        let held_h = content_height(&msgs, &mut state, 1.05);
        assert!(
            held_h + 0.5 >= tall_h,
            "a momentary dip must be held: {tall_h} -> {held_h}"
        );
        let mut settled_h = held_h;
        for step in 0..150 {
            settled_h = content_height(&msgs, &mut state, 1.1 + step as f64 * 0.016);
        }
        let natural_h = content_height(&msgs, &mut StreamState::default(), 10.0);
        assert!(
            tall_h - natural_h > 100.0,
            "fixture must actually shrink: {tall_h} -> {natural_h}"
        );
        assert!(
            (settled_h - natural_h).abs() < 2.0,
            "blank space stayed under the live turn: settled {settled_h}, content {natural_h}"
        );
    }

    fn painted_lines(msg: &ChatMessage, state: &mut StreamState) -> Vec<String> {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let t = Tokens::default();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 600.0),
                )),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        std::slice::from_ref(msg),
                        StreamGeom {
                            col_w: 760.0,
                            side_pad: 50.0,
                        },
                        state,
                    );
                });
            });
            texts = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            texts.extend(palette::accessible_labels(&out));
        }
        texts
    }

    fn has_line(lines: &[String], needle: &str) -> bool {
        lines.iter().any(|s| s.contains(needle))
    }

    #[test]
    fn message_actions_are_icon_only_with_accessible_labels() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut done = ChatMessage::local("assistant", "Fixed the clamp.");
        done.status = Some("final".into());
        let msgs = vec![ChatMessage::local("user", "fix it"), done];
        let mut state = StreamState::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            &mut state,
                        );
                    });
                },
            ));
        }
        let out = out.unwrap();
        let painted: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        for word in ["Reply", "Reuse", "Copy"] {
            assert!(
                !painted.iter().any(|s| s == word),
                "{word} must be icon-only: {painted:?}"
            );
        }
        let labels = palette::accessible_labels(&out);
        for label in [
            "Copy prompt",
            "Reuse: load prompt into composer",
            "Reply: quote this prompt in composer",
            "Reply to this response",
            "Copy response",
        ] {
            assert!(labels.iter().any(|l| l == label), "{label}: {labels:?}");
        }
    }

    #[test]
    fn promise_closer_stays_in_progress_until_the_turn_really_ends() {
        let promise = "I'll investigate the crash.";
        let mut msg = ChatMessage::local("assistant", promise);
        msg.status = Some("final".into());
        msg.tool_steps = vec![ChatToolStep {
            name: "exec_test".into(),
            status: Some("ok".into()),
            ..Default::default()
        }];

        let mut state = StreamState {
            turn_continuing: true,
            ..Default::default()
        };
        let open = painted_lines(&msg, &mut state);
        assert!(has_line(&open, "Working..."), "{open:?}");
        assert!(!has_line(&open, "investigate"), "{open:?}");
        assert!(
            !has_line(&open, "Copy"),
            "no finished footer while continuing"
        );

        let mut snap = RunSnapshot {
            state: RunState::Running,
            substate: None,
            ..Default::default()
        };
        snap.rounds.used = 4;
        snap.rounds.budget = 8;
        state.sync_live_run(Some(&snap));
        let live = painted_lines(&msg, &mut state);
        assert!(has_line(&live, "Working..."), "{live:?}");
        assert!(!has_line(&live, "investigate"), "{live:?}");

        state.turn_continuing = false;
        state.sync_live_run(None);
        let capped = painted_lines(&msg, &mut state);
        assert!(has_line(&capped, "investigate"), "{capped:?}");
        assert!(
            has_line(&capped, "Copy response"),
            "a capped closer is the answer"
        );

        let mut stopped = ChatMessage::local("assistant", "Turn stopped.");
        stopped.status = Some("stopped".into());
        state.turn_continuing = true;
        let stop = painted_lines(&stopped, &mut state);
        assert!(has_line(&stop, "Turn stopped."), "{stop:?}");
        assert!(has_line(&stop, "Copy"), "{stop:?}");

        let mut done = ChatMessage::local("assistant", "Fixed the clamp in decode.");
        done.status = Some("final".into());
        let answer = painted_lines(&done, &mut state);
        assert!(
            has_line(&answer, "Fixed the clamp in decode."),
            "{answer:?}"
        );
        assert!(has_line(&answer, "Copy"), "{answer:?}");
        assert!(!has_line(&answer, "Working..."), "{answer:?}");

        let mut running = ChatMessage::local("assistant", "I'll fix the null check.");
        running.status = Some("continuing".into());
        assert!(running.is_placeholder());
        state.turn_continuing = true;
        let fixing = painted_lines(&running, &mut state);
        assert!(has_line(&fixing, "Working..."), "{fixing:?}");
        assert!(!has_line(&fixing, "null check"), "{fixing:?}");
    }

    #[test]
    fn active_placeholder_shows_live_status_and_falls_back_to_host_text() {
        let msg = running_placeholder(&[("exec_test", "running")]);
        let texts = |state: &mut StreamState| {
            let ctx = egui::Context::default();
            let mut texts = Vec::new();
            for _ in 0..2 {
                let t = Tokens::default();
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 600.0),
                    )),
                    ..Default::default()
                };
                let out = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            std::slice::from_ref(&msg),
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                });
                texts = out
                    .shapes
                    .iter()
                    .filter_map(|c| match &c.shape {
                        egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
            }
            texts
        };

        let mut state = StreamState::default();
        let host = texts(&mut state);
        assert!(host.iter().any(|s| s == "Working..."), "{host:?}");
        assert!(!host.iter().any(|s| s == &msg.text), "{host:?}");

        let mut snap = RunSnapshot {
            state: RunState::Running,
            substate: Some(RunSubstate::WaitingTool),
            ..Default::default()
        };
        snap.rounds.used = 12;
        snap.rounds.budget = 8;
        snap.rounds.nudge = 4;
        state.sync_live_run(Some(&snap));
        let shown = texts(&mut state);
        assert!(shown.iter().any(|s| s == "Running tests..."), "{shown:?}");
        assert!(
            !shown.iter().any(|s| s == &msg.text),
            "static text replaced"
        );

        state.sync_live_run(None);
        assert!(texts(&mut state).iter().any(|s| s == "Working..."));
    }

    #[test]
    fn scrolling_up_unpins_and_new_messages_raise_new_output() {
        let mut s = StreamState::default();
        s.observe(500.0, 500.0, 1000.0, 4);
        assert!(s.pin_to_bottom);
        s.observe(100.0, 500.0, 1000.0, 4);
        assert!(!s.pin_to_bottom);
        assert!(!s.has_new_output(4));
        assert!(s.has_new_output(6));
        s.request_jump();
        assert!(s.pin_to_bottom && s.jump_requested);
    }

    /// One frame of the stream with `events`; returns every painted text with its center and
    /// the text copied to the clipboard this frame, if any.
    fn stream_frame(
        ctx: &egui::Context,
        msgs: &[ChatMessage],
        state: &mut StreamState,
        events: Vec<egui::Event>,
    ) -> (Vec<(String, egui::Pos2)>, Option<String>) {
        let t = Tokens::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 400.0),
            )),
            events,
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show(
                    ui,
                    &t,
                    "s",
                    msgs,
                    StreamGeom {
                        col_w: 760.0,
                        side_pad: 50.0,
                    },
                    state,
                );
            });
        });
        let copied = out.platform_output.commands.iter().find_map(|c| match c {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        });
        let texts = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.pos + ts.galley.rect.center().to_vec2(),
                )),
                _ => None,
            })
            .collect();
        (texts, copied)
    }

    fn click(pos: egui::Pos2, button: egui::PointerButton) -> Vec<Vec<egui::Event>> {
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![
            vec![egui::Event::PointerMoved(pos)],
            vec![press(true)],
            vec![press(false)],
            // A new popup area spends its first frame on a sizing pass.
            vec![],
        ]
    }

    fn at(texts: &[(String, egui::Pos2)], needle: &str) -> Option<egui::Pos2> {
        texts.iter().find(|(t, _)| t == needle).map(|(_, p)| *p)
    }

    #[test]
    fn right_click_on_bubbles_offers_copy_reply_and_reuse() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let prompt = "Why is `len` **off** by one?";
        let answer = "The loop uses `<=`.

- fix the bound";
        let msgs = vec![
            ChatMessage::local("user", prompt),
            ChatMessage::local("assistant", answer),
        ];
        let (texts, _) = stream_frame(&ctx, &msgs, &mut state, vec![]);
        let (texts, _) = if at(&texts, prompt).is_none() {
            stream_frame(&ctx, &msgs, &mut state, vec![])
        } else {
            (texts, None)
        };
        let bubble = at(&texts, prompt).expect("user bubble painted");

        // Right-click the user bubble: the user menu opens, with Reuse.
        let mut texts = Vec::new();
        for events in click(bubble, egui::PointerButton::Secondary) {
            texts = stream_frame(&ctx, &msgs, &mut state, events).0;
        }
        assert!(at(&texts, "Copy as plain text").is_some(), "{texts:?}");
        let reuse = at(&texts, "Reuse prompt").expect("user menu has Reuse");
        assert!(at(&texts, "Copy as Markdown").is_none());

        for events in click(reuse, egui::PointerButton::Primary) {
            texts = stream_frame(&ctx, &msgs, &mut state, events).0;
        }
        assert_eq!(state.pending_reuse.as_deref(), Some(prompt));
        assert!(
            at(&texts, "Reuse prompt").is_none(),
            "menu closes after a pick"
        );

        // Right-click the response: Markdown and plain-text copies, no Reuse.
        // Prose paints word by word.
        let reply_text = at(&texts, "loop ").expect("response painted");
        for events in click(reply_text, egui::PointerButton::Secondary) {
            texts = stream_frame(&ctx, &msgs, &mut state, events).0;
        }
        assert!(at(&texts, "Reuse prompt").is_none());
        let plain = at(&texts, "Copy as plain text").expect("response menu");
        let mut copied = None;
        for events in click(plain, egui::PointerButton::Primary) {
            let (t, c) = stream_frame(&ctx, &msgs, &mut state, events);
            texts = t;
            copied = copied.or(c);
        }
        assert_eq!(
            copied.as_deref(),
            Some(
                "The loop uses <=.

- fix the bound"
            )
        );

        // Escape closes an open menu without acting.
        for events in click(reply_text, egui::PointerButton::Secondary) {
            texts = stream_frame(&ctx, &msgs, &mut state, events).0;
        }
        assert!(at(&texts, "Reply").is_some());
        let key = |pressed| egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        stream_frame(&ctx, &msgs, &mut state, vec![key(true)]);
        let (texts, _) = stream_frame(&ctx, &msgs, &mut state, vec![key(false)]);
        assert!(at(&texts, "Reply").is_none(), "{texts:?}");
    }

    fn run_stream(ctx: &egui::Context, msgs: &[ChatMessage], state: &mut StreamState) {
        let t = Tokens::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 300.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show(
                    ui,
                    &t,
                    "s",
                    msgs,
                    StreamGeom {
                        col_w: 760.0,
                        side_pad: 50.0,
                    },
                    state,
                );
            });
        });
    }

    #[test]
    fn a_chat_summary_renders_as_a_collapsible_card() {
        let mut summary = ChatMessage::local(
            "system",
            "## Goal
Fix the parser

## Done so far
Patched src/p.rs

## Findings
SECRET_DETAIL_LINE",
        );
        summary.status = Some("summary".into());
        summary.model = Some("gemini-4-neon".into());
        summary.usage = Some(TokenUsage {
            prompt_tokens: 152_000,
            completion_tokens: 900,
            total_tokens: 152_900,
            cached_tokens: Some(140_000),
        });
        summary.compaction = Some(super::super::client::CompactionInfo {
            replaced_messages: 40,
            kept_tail_turns: 2,
            cache: "warm".into(),
            archive: Some(".petard/chat-archive/chat-1.json".into()),
            automatic: true,
            tokens_before: Some(163_400),
        });
        assert_eq!(
            summary_meta(&summary),
            "automatic at 163k tokens · replaced 40 messages · kept the last 2 turns · gemini-4-neon · 152k in (140k cached), 900 out"
        );
        let msgs = vec![summary, ChatMessage::local("user", "next question")];
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let texts = |ctx: &egui::Context, state: &mut StreamState| {
            let t = Tokens::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                },
            );
            out.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(
                    "
",
                )
        };
        let collapsed = texts(&ctx, &mut state);
        assert!(collapsed.contains("Conversation summary"), "{collapsed}");
        assert!(collapsed.contains("Fix the parser"));
        assert!(
            !collapsed.contains("SECRET_DETAIL_LINE"),
            "collapsed shows the first lines only"
        );
        state.expanded_delegations.extend(
            state
                .expanded_delegations
                .clone()
                .into_iter()
                .chain((0..2).map(|i| format!("summary:{}", msg_key(i, &msgs[i])))),
        );
        let open = texts(&ctx, &mut state);
        assert!(open.contains("SECRET_DETAIL_LINE"), "{open}");
        assert!(open.contains(".petard/chat-archive/chat-1.json"));
    }

    #[test]
    fn stream_stays_pinned_while_messages_append_at_the_bottom() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut msgs: Vec<ChatMessage> = Vec::new();
        for i in 0..30 {
            msgs.push(ChatMessage::local("assistant", &format!("line {i}")));
            run_stream(&ctx, &msgs, &mut state);
            run_stream(&ctx, &msgs, &mut state);
            assert!(state.pin_to_bottom, "unpinned after {i} appends");
        }
        assert!(
            state.last_offset > 0.0,
            "content overflows and follows the tail"
        );
    }

    #[test]
    fn scrolled_up_reader_keeps_offset_and_sees_the_pill() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let mut msgs: Vec<ChatMessage> = (0..40)
            .map(|i| ChatMessage::local("assistant", &format!("line {i}")))
            .collect();
        for _ in 0..3 {
            run_stream(&ctx, &msgs, &mut state);
        }
        assert!(state.pin_to_bottom);

        let wheel = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 300.0),
            )),
            events: vec![
                egui::Event::PointerMoved(egui::pos2(450.0, 150.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, 600.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut pill_seen = false;
        for raw in [wheel, egui::RawInput::default(), egui::RawInput::default()] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 300.0),
                )),
                ..raw
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        &msgs,
                        StreamGeom {
                            col_w: 760.0,
                            side_pad: 50.0,
                        },
                        &mut state,
                    );
                });
            });
            pill_seen |= format!("{:?}", out.shapes).contains("Jump to latest");
        }
        assert!(!state.pin_to_bottom, "wheel up unpins");
        assert!(pill_seen, "Jump to latest pill is painted");
        // Let the wheel's smooth-scroll animation settle before sampling the reading position.
        for _ in 0..60 {
            run_stream(&ctx, &msgs, &mut state);
        }
        assert!(!state.pin_to_bottom);
        let reading_at = state.last_offset;

        msgs.push(ChatMessage::local("assistant", "fresh output"));
        run_stream(&ctx, &msgs, &mut state);
        run_stream(&ctx, &msgs, &mut state);
        assert!(
            (state.last_offset - reading_at).abs() < 0.5,
            "offset unchanged"
        );
        assert!(state.has_new_output(msgs.len()));

        state.request_jump();
        run_stream(&ctx, &msgs, &mut state);
        run_stream(&ctx, &msgs, &mut state);
        assert!(state.pin_to_bottom, "jump returns to the tail");
    }

    #[test]
    fn asymmetric_stream_renders_markdown_thinking_timeline_and_footer_meta() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        state.sync_waiting_model(true);
        assert!(state.waiting_model_since.is_some());
        state.sync_waiting_model(false);
        assert!(state.waiting_model_since.is_none());

        let mut user = ChatMessage::local("user", "Inspect 0x401000");
        user.id = 1;
        user.status = Some("steer".into());

        let mut asst = ChatMessage::local(
            "assistant",
            "## Diagnosis\nPatched **bounds** at `0x401000` (`op-0005`, Rev #2).\n\n```c\nreturn 0;\n```",
        );
        asst.id = 2;
        asst.model = Some("grok-4".into());
        asst.rounds = Some(2);
        asst.duration_ms = Some(1400);
        asst.usage = Some(TokenUsage {
            prompt_tokens: 200,
            completion_tokens: 100,
            total_tokens: 300,
            cached_tokens: None,
        });
        asst.thinking = vec![ThinkingSegment {
            round: 1,
            text: "checking register state".into(),
            duration_ms: Some(600),
        }];
        asst.tool_steps = vec![ChatToolStep {
            id: Some("c1".into()),
            op_id: Some("op-0005".into()),
            name: "read_memory".into(),
            args_preview: Some(r#"{"addr":"0x401000"}"#.into()),
            status: Some("ok".into()),
            duration_ms: Some(15),
            ..Default::default()
        }];

        assert_eq!(
            assistant_footer_meta(&asst).as_deref(),
            Some("2 rounds | 1.4s | 300 tok")
        );

        let msgs = vec![user, asst];
        run_stream(&ctx, &msgs, &mut state);
        assert!(state.take_pending_links().is_empty());
        assert!(state.take_pending_reuse().is_none());
    }

    fn run_stream_at(
        ctx: &egui::Context,
        size: Vec2,
        col_w: f32,
        msgs: &[ChatMessage],
        state: &mut StreamState,
    ) -> String {
        let t = Tokens::default();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        msgs,
                        StreamGeom {
                            col_w,
                            side_pad: 0.0,
                        },
                        state,
                    );
                });
            },
        );
        format!("{:?}", out.shapes)
    }

    fn galley_rect(out: &egui::FullOutput, text: &str) -> Option<Rect> {
        out.shapes.iter().find_map(|c| match &c.shape {
            egui::Shape::Text(ts) if ts.galley.text() == text => {
                Some(Rect::from_min_size(ts.pos, ts.galley.size()))
            }
            _ => None,
        })
    }

    fn run_stream_docked(
        ctx: &egui::Context,
        page_w: f32,
        msgs: &[ChatMessage],
        state: &mut StreamState,
    ) -> (egui::FullOutput, f32) {
        let t = Tokens::default();
        let (col_w, side_pad) = layout::aligned_column(page_w, RAIL_COL_W);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(page_w, 6000.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(ctx, |ui| {
                        show(ui, &t, "s", msgs, StreamGeom { col_w, side_pad }, state);
                    });
            },
        );
        (out, side_pad + col_w)
    }

    #[test]
    fn steer_pill_sits_above_text_that_wraps_across_the_bubble() {
        for (status, pill) in [
            ("steer", "Steer"),
            ("steer_undelivered", "Steer (undelivered)"),
        ] {
            let ctx = egui::Context::default();
            let mut state = StreamState::default();
            let mut m = ChatMessage::local("user", "steer that never lands");
            m.id = 3;
            m.status = Some(status.into());
            let msgs = [m];
            let mut out = None;
            for _ in 0..2 {
                out = Some(run_stream_docked(&ctx, 686.0, &msgs, &mut state).0);
            }
            let out = out.unwrap();
            let pill_r = galley_rect(&out, pill).expect("pill painted");
            let text_r = galley_rect(&out, "steer that never lands").expect("text painted");
            assert!(
                text_r.top() >= pill_r.bottom() + 2.0,
                "{status}: text starts below the pill with a gap"
            );
            assert!(
                text_r.height() < 24.0,
                "{status}: text stays on one line, got {} px",
                text_r.height()
            );
        }
    }

    #[test]
    fn docked_686_stream_never_runs_past_the_column_edge() {
        let mut body: String = (0..40)
            .map(|k| {
                format!(
                    "{}see `g_counter` at 0x4040c0, op-0001 and Rev #9.\n\n",
                    "ab ".repeat(k)
                )
            })
            .collect();
        body.push_str("```c\nint g_counter = 42; /* a fairly long line of C that keeps going past the column */\n```");
        let mut asst = ChatMessage::local("assistant", &body);
        asst.id = 2;
        asst.status = Some("stopped".into());
        let step = |name: &str, status: &str| -> ChatToolStep {
            serde_json::from_value(serde_json::json!({
                "id": name, "op_id": "op-0001", "name": name, "status": status,
                "duration_ms": 12345,
                "args_preview": "{\"addr\":4210880,\"data\":\"2a00000000000000\",\"pid\":36}"
            }))
            .unwrap()
        };
        asst.tool_steps = vec![
            step("write_memory", "running"),
            step("read_memory", "error"),
        ];
        let mut steer = ChatMessage::local("user", "steer that never lands");
        steer.id = 1;
        steer.status = Some("steer_undelivered".into());
        let msgs = [steer, asst];
        for page_w in (600..=760).step_by(8) {
            let ctx = egui::Context::default();
            let mut state = StreamState::default();
            state.expanded_groups.insert("tools:id:2".into());
            let mut res = None;
            for _ in 0..2 {
                res = Some(run_stream_docked(&ctx, page_w as f32, &msgs, &mut state));
            }
            let (out, col_right) = res.unwrap();
            let shapes = format!("{:?}", out.shapes);
            for want in ["Rev #9", "Copy", "stopped", "0x4040c0"] {
                assert!(shapes.contains(want), "{page_w}: {want} painted");
            }
            for c in &out.shapes {
                let r = c.shape.visual_bounding_rect();
                if r.is_positive() && r.left() < col_right {
                    assert!(
                        r.right() <= col_right + 1.0,
                        "{page_w}: shape ends at {} past column edge {col_right}: {:?}",
                        r.right(),
                        c.shape
                    );
                }
            }
        }
    }

    #[test]
    fn host_steer_status_renders_the_steer_pill() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut steer: ChatMessage = serde_json::from_value(serde_json::json!({
            "id": 5, "role": "user", "text": "check rsp first", "status": "steer"
        }))
        .unwrap();
        let shapes = run_stream_at(
            &ctx,
            Vec2::new(900.0, 400.0),
            686.0,
            &[steer.clone()],
            &mut state,
        );
        assert!(shapes.contains("\"Steer\""), "steer pill painted");
        steer.status = Some("steer_undelivered".into());
        let shapes = run_stream_at(&ctx, Vec2::new(900.0, 400.0), 686.0, &[steer], &mut state);
        assert!(shapes.contains("Steer (undelivered)"));
    }

    /// #145: host transcript after two mid-turn steers. The live status line belongs to the
    /// running segment below the steers; the sealed segment above is a quiet note.
    #[test]
    fn live_status_renders_below_mid_turn_steers_not_in_the_sealed_segment() {
        let msgs: Vec<ChatMessage> = serde_json::from_value(serde_json::json!([
            { "id": 1, "role": "user", "text": "inspect", "turn_id": "t-1" },
            {
                "id": 2, "role": "assistant", "text": "Steered; continuing below.",
                "turn_id": "t-1", "status": "segment",
                "tool_steps": [{ "id": "c1", "round": 1, "name": "read_memory", "status": "ok" }]
            },
            { "id": 3, "role": "user", "text": "check rsp first", "turn_id": "t-1", "status": "steer" },
            { "id": 5, "role": "user", "text": "then dump the stack", "turn_id": "t-1", "status": "steer" },
            {
                "id": 6, "role": "assistant", "text": "Running model turn...",
                "turn_id": "t-1", "status": "running",
                "tool_steps": [{ "id": "c3", "round": 3, "name": "exec_test", "status": "running" }]
            }
        ]))
        .unwrap();
        assert!(msgs[1].is_steer_segment() && !msgs[1].is_placeholder());
        assert!(msgs[4].is_placeholder() && !msgs[4].is_steer_segment());

        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut snap = RunSnapshot {
            state: RunState::Running,
            substate: Some(RunSubstate::WaitingTool),
            ..Default::default()
        };
        snap.rounds.used = 3;
        snap.rounds.budget = 8;
        state.sync_live_run(Some(&snap));
        let mut res = None;
        for _ in 0..2 {
            res = Some(run_stream_docked(&ctx, 900.0, &msgs, &mut state));
        }
        let (out, _) = res.unwrap();
        let rect_of = |pred: &dyn Fn(&str) -> bool| {
            out.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(ts) if pred(ts.galley.text()) => {
                    Some(Rect::from_min_size(ts.pos, ts.galley.size()))
                }
                _ => None,
            })
        };
        let note = rect_of(&|s| s == "Steered; continuing below.").expect("segment note");
        let steer2 = rect_of(&|s| s == "then dump the stack").expect("second steer");
        let live = rect_of(&|s| s == "Running tests...").expect("live status line");
        assert!(
            note.bottom() <= steer2.top(),
            "sealed segment sits above the steers"
        );
        assert!(
            steer2.bottom() <= live.top(),
            "live work renders below the last steer"
        );
        let shapes = format!("{:?}", out.shapes);
        assert_eq!(
            shapes.matches("Running tests...").count(),
            1,
            "one live line"
        );
    }

    #[test]
    fn first_user_message_has_no_blank_gap_before_its_actions() {
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let mut user = ChatMessage::local("user", "why did it crash?");
        user.id = 1;
        let mut asst = ChatMessage::local("assistant", "SIGSEGV at 0x401000.");
        asst.id = 2;
        let msgs = [user, asst];
        for _ in 0..2 {
            run_stream_at(&ctx, Vec2::new(900.0, 800.0), 686.0, &msgs, &mut state);
        }
        let user_h = state.measured_heights["id:1"];
        assert!(
            user_h < 100.0,
            "first user message block is {user_h} px tall (bubble + actions only)"
        );
    }

    #[test]
    fn inline_deep_link_chips_never_wrap_one_char_per_line() {
        let text = "Applied the bounds fix and recorded it as Rev #9";
        let mut tallest = 0.0_f32;
        for w in (160..=420).step_by(6) {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let mut h = 0.0;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(w as f32 + 16.0, 400.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let top = ui.cursor().top();
                        let mut code = HashSet::new();
                        markdown::render(ui, &t, "m", text, None, &mut code);
                        h = ui.cursor().top() - top;
                    });
                },
            );
            tallest = tallest.max(h);
        }
        assert!(
            tallest < 80.0,
            "paragraph grew to {tallest} px at some width"
        );
    }

    #[test]
    fn culls_long_transcript_above_100_messages_to_viewport_window() {
        // Pure math check on 150 items of 100 px each.
        let heights = vec![100.0_f32; 150];
        let (range, top, bot) = compute_cull_window(&heights, 5000.0, 400.0, 200.0);
        assert!(
            range.len() < 20,
            "rendered window should be small: {range:?}"
        );
        assert!(top > 0.0 && bot > 0.0);
        let rendered_h: f32 = heights[range.clone()].iter().sum();
        assert!((top + rendered_h + bot - 15_000.0).abs() < 0.1);

        // Headless stream render with 150 messages culls to a tail window while pinned.
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let msgs: Vec<ChatMessage> = (0..150)
            .map(|i| {
                let mut m = ChatMessage::local("assistant", &format!("turn {i}"));
                m.id = (i + 1) as u64;
                m
            })
            .collect();
        run_stream(&ctx, &msgs, &mut state);
        run_stream(&ctx, &msgs, &mut state);
        assert!(
            state.last_rendered_range.len() < 40,
            "expected culled window, rendered {:?}",
            state.last_rendered_range
        );
        assert_eq!(state.last_rendered_range.end, 150);
    }

    #[test]
    fn renders_gate_resolution_audit_pills_for_approved_and_rejected_writes() {
        let approved = GateResolution {
            pause_id: Some(7),
            tool: Some("write_memory".into()),
            decision: Some("approve".into()),
            summary: None,
            addr: Some(serde_json::json!("0x401000")),
            len: Some(4),
            op_id: Some("op-0007".into()),
        };
        let rejected = GateResolution {
            pause_id: Some(8),
            tool: Some("write_memory".into()),
            decision: Some("reject".into()),
            summary: Some("0x402000 out of bounds".into()),
            addr: None,
            len: None,
            op_id: None,
        };
        let (ok_label, ok_tone) = format_gate_resolution(&approved);
        assert_eq!(ok_label, "Approved write_memory 0x401000 (4B)");
        assert_eq!(ok_tone, GateDecisionTone::Approved);

        let (rej_label, rej_tone) = format_gate_resolution(&rejected);
        assert_eq!(rej_label, "Rejected write_memory 0x402000 out of bounds");
        assert_eq!(rej_tone, GateDecisionTone::Rejected);

        // F10 at a Mutation Gate: the host records `stepped`, which is an approval.
        for decision in ["stepped", "approved"] {
            let gr = GateResolution {
                decision: Some(decision.into()),
                addr: Some(serde_json::json!(4210880u64)),
                len: Some(8),
                ..approved.clone()
            };
            assert_eq!(
                format_gate_resolution(&gr),
                (
                    "Approved write_memory 0x4040c0 (8B)".to_string(),
                    GateDecisionTone::Approved
                )
            );
        }

        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let mut msg = ChatMessage::local("assistant", "Applied approved patch.");
        msg.id = 10;
        msg.gate_resolutions = vec![approved, rejected];
        let msgs = [msg];

        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 400.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        &t,
                        "s",
                        &msgs,
                        StreamGeom {
                            col_w: 760.0,
                            side_pad: 50.0,
                        },
                        &mut state,
                    );
                });
            },
        );
        let shapes = format!("{:?}", out.shapes);
        assert!(shapes.contains("Approved write_memory 0x401000 (4B)"));
        assert!(shapes.contains("Rejected write_memory 0x402000 out of bounds"));
    }

    #[test]
    fn user_bubble_survives_minimized_column() {
        for col_w in [0.0_f32, 16.0, 32.0, 47.0, f32::NAN] {
            let (floor, max_w) = user_bubble_span(col_w);
            assert!(
                floor <= max_w && floor.is_finite() && max_w.is_finite(),
                "col {col_w}: floor {floor} ceiling {max_w}"
            );
        }
        let (floor, max_w) = user_bubble_span(760.0);
        assert!((floor - 48.0).abs() < 1e-3);
        assert!((max_w - 760.0 * USER_MAX_FRAC).abs() < 1e-3);

        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        let msg = ChatMessage::local("user", "inspect the minimized window");
        for col_w in [0.0_f32, 16.0, 32.0, 47.0, 760.0] {
            run_stream_at(
                &ctx,
                Vec2::new(col_w.max(1.0), 400.0),
                col_w,
                std::slice::from_ref(&msg),
                &mut state,
            );
        }
    }

    #[test]
    fn assistant_response_reveals_incrementally_and_skip_shows_full_text() {
        if crate::motion::reduce_motion() {
            return;
        }
        let ctx = egui::Context::default();
        let mut state = StreamState::default();

        let mut user = ChatMessage::local("user", "Why did the test fail?");
        user.id = 1;
        let mut placeholder = ChatMessage::local("assistant", "Running model...");
        placeholder.id = 2;
        placeholder.status = Some("running".into());

        // Frame 1: seed session with an in-progress placeholder.
        run_stream_at(
            &ctx,
            Vec2::new(820.0, 500.0),
            760.0,
            &[user.clone(), placeholder],
            &mut state,
        );
        assert!(!state.reveal.has_active());

        // Frame 2: host delivers the final response -> starts incremental reveal.
        let mut final_asst = ChatMessage::local(
            "assistant",
            "Root cause identified: the ring buffer index wrapped around without masking the \
             capacity, causing an out-of-bounds read at the tail marker FINAL_SENTINEL_TOKEN.",
        );
        final_asst.id = 2;
        final_asst.status = Some("final".into());
        final_asst.rounds = Some(2);

        let shapes_revealing = run_stream_at(
            &ctx,
            Vec2::new(820.0, 500.0),
            760.0,
            &[user.clone(), final_asst.clone()],
            &mut state,
        );
        assert!(state.reveal.has_active());
        assert!(
            shapes_revealing.contains("Skip"),
            "revealing frame should show Skip action"
        );
        assert!(
            !shapes_revealing.contains("FINAL_SENTINEL_TOKEN"),
            "first reveal frame should not dump the entire tail yet"
        );

        // Skipping immediately reveals the full text and restores the completed footer.
        state.reveal.finish_key("id:2");
        let shapes_done = run_stream_at(
            &ctx,
            Vec2::new(820.0, 500.0),
            760.0,
            &[user, final_asst],
            &mut state,
        );
        assert!(!state.reveal.has_active());
        assert!(shapes_done.contains("FINAL_SENTINEL_TOKEN"));
        assert!(shapes_done.contains("2 rounds"));
    }

    #[test]
    fn top_scroll_scrim_is_absent_at_rest_and_fades_well_bg_when_scrolled() {
        let viewport = Rect::from_min_size(Pos2::new(10.0, 40.0), Vec2::new(600.0, 400.0));
        let render_scrim = |show_rail: bool, offset_y: f32| -> Vec<egui::epaint::Mesh> {
            let ctx = egui::Context::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            paint_top_scroll_scrim(
                                ui.painter(),
                                viewport,
                                viewport.x_range(),
                                show_rail,
                                offset_y,
                            );
                        });
                },
            );
            out.shapes
                .into_iter()
                .filter_map(|c| match c.shape {
                    egui::Shape::Mesh(m) => Some((*m).clone()),
                    _ => None,
                })
                .collect()
        };

        // At rest (`scroll_offset == 0`): no scrim obscures the top-padded messages.
        assert!(
            render_scrim(false, 0.0).is_empty(),
            "top fade scrim must stay hidden when scroll_offset == 0"
        );

        // When scrolled without right-hand rail: fades WELL_BG 100% -> 0% over TOP_FADE_H,
        // includes subtle top elevation shadow, and leaves scrollbar clearance on the right.
        let scrolled = render_scrim(false, 48.0);
        assert_eq!(
            scrolled.len(),
            2,
            "scrolled viewport should paint gradient fade scrim + subtle elevation shadow"
        );
        let fade = &scrolled[0];
        let min_y = fade
            .vertices
            .iter()
            .map(|v| v.pos.y)
            .fold(f32::INFINITY, f32::min);
        let max_y = fade
            .vertices
            .iter()
            .map(|v| v.pos.y)
            .fold(f32::NEG_INFINITY, f32::max);
        let max_x = fade
            .vertices
            .iter()
            .map(|v| v.pos.x)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!((min_y - viewport.top()).abs() < 0.1);
        assert!((max_y - (viewport.top() + TOP_FADE_H)).abs() < 0.1);
        assert!(
            max_x <= viewport.right() - SCROLLBAR_CLEARANCE + 0.1,
            "scrim must stop clear of the scrollbar when rail is hidden: max_x={max_x}"
        );
        let min_x = fade
            .vertices
            .iter()
            .map(|v| v.pos.x)
            .fold(f32::INFINITY, f32::min);
        assert!(
            min_x >= viewport.left() + palette::R_ISLAND.nw as f32 - 0.1,
            "scrim must stay off the island's rounded top-left corner: min_x={min_x}"
        );
        let top_col = fade.vertices.first().unwrap().color;
        let bot_col = fade.vertices.last().unwrap().color;
        assert_eq!(top_col, palette::WELL_BG);
        assert_eq!(bot_col.a(), 0);

        // When right-hand rail is active, scroll_rect is already strictly left of the rail, so
        // the scrim spans the full scroll_rect width cleanly.
        let with_rail = render_scrim(true, 48.0);
        let rail_max_x = with_rail[0]
            .vertices
            .iter()
            .map(|v| v.pos.x)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!((rail_max_x - viewport.right()).abs() < 0.1);
    }

    #[test]
    fn bottom_scroll_scrim_fades_above_the_composer_only_when_more_is_below() {
        let viewport = Rect::from_min_size(Pos2::new(10.0, 40.0), Vec2::new(600.0, 400.0));
        let column = viewport.x_range();
        let render = |below: f32| -> Vec<egui::epaint::Mesh> {
            let ctx = egui::Context::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            paint_bottom_scroll_scrim(ui.painter(), viewport, column, false, below);
                        });
                },
            );
            out.shapes
                .into_iter()
                .filter_map(|c| match c.shape {
                    egui::Shape::Mesh(m) => Some((*m).clone()),
                    _ => None,
                })
                .collect()
        };

        assert!(
            render(0.0).is_empty(),
            "no bottom scrim while the view sits at the newest message"
        );

        let scrolled = render(120.0);
        assert_eq!(scrolled.len(), 2, "fade + soft shadow when more is below");
        let fade = &scrolled[0];
        let ys: Vec<f32> = fade.vertices.iter().map(|v| v.pos.y).collect();
        let max_y = ys.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        let min_y = ys.iter().cloned().fold(f32::INFINITY, f32::min);
        assert!((max_y - viewport.bottom()).abs() < 0.1);
        assert!((min_y - (viewport.bottom() - TOP_FADE_H)).abs() < 0.1);
        // Opaque WELL_BG at the bottom edge, clear at the top of the band.
        assert_eq!(fade.vertices.first().unwrap().color, palette::WELL_BG);
        assert_eq!(fade.vertices.last().unwrap().color.a(), 0);
        let max_x = fade
            .vertices
            .iter()
            .map(|v| v.pos.x)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(max_x <= viewport.right() - SCROLLBAR_CLEARANCE + 0.1);
    }

    #[test]
    fn transcript_blocks_stay_within_the_column_even_with_a_long_link() {
        // At a wide window a long markdown link was laid out as one non-wrapping label; egui
        // grew the column to fit it and every later block (tool group, round rows) ran ~80 pt
        // past the composer's right edge.
        let user = ChatMessage::local("user", "summarize the risks");
        let mut done = ChatMessage::local(
            "assistant",
            &format!(
                "Risk: [{}](https://example.com/very/long) and the rest of the sentence.",
                "at the exact end of the prefix and counts lines for code fences ".repeat(3)
            ),
        );
        done.status = Some("final".into());
        done.tool_steps = vec![
            ChatToolStep {
                name: "workspace_read".into(),
                status: Some("ok".into()),
                ..Default::default()
            },
            ChatToolStep {
                name: "workspace_grep".into(),
                status: Some("error".into()),
                ..Default::default()
            },
        ];
        let msgs = [user, done];
        let (col_w, side_pad) = (840.0, 300.0);
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let mut panel_left = 0.0;
        let mut out = None;
        for _ in 0..3 {
            // Show the whole answer, not the first words of its reveal.
            state.reveal.finish_key("idx:1");
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1500.0, 900.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        panel_left = ui.max_rect().left();
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom { col_w, side_pad },
                            &mut state,
                        );
                    });
                },
            ));
        }
        let out = out.unwrap();
        let col_l = panel_left + side_pad;
        let col_r = col_l + col_w;
        let mut checked = 0;
        for c in &out.shapes {
            let rect = match &c.shape {
                egui::Shape::Rect(r) => r.rect,
                egui::Shape::Text(ts) => ts.visual_bounding_rect(),
                _ => continue,
            };
            // Only transcript content (starts inside the column); the rail sits to the right.
            if rect.left() < col_l - 4.0 || rect.left() > col_r || !rect.is_positive() {
                continue;
            }
            let visible = rect.intersect(c.clip_rect);
            if !visible.is_positive() {
                continue;
            }
            checked += 1;
            assert!(
                visible.right() <= col_r + SCRIM_COLUMN_MARGIN + 0.5,
                "block at x {:.0}..{:.0} runs past the column (..{col_r:.0})",
                visible.left(),
                visible.right()
            );
        }
        assert!(checked > 10, "expected transcript shapes, got {checked}");
        let painted = format!("{:?}", out.shapes);
        assert!(painted.contains("sentence."), "answer must be fully shown");
        let group_row = out.shapes.iter().any(|c| match &c.shape {
            egui::Shape::Rect(r) => {
                r.fill == palette::SURFACE_1 && (r.rect.right() - col_r).abs() < 0.5
            }
            _ => false,
        });
        assert!(
            group_row,
            "tool group row should end exactly at the column edge"
        );
    }

    #[test]
    fn scroll_scrims_stay_within_the_text_column() {
        // Wide window: an 840 pt column centred in a 1500 pt viewport leaves empty gutters
        // that must not get a dark band.
        let viewport = Rect::from_min_size(Pos2::new(0.0, 40.0), Vec2::new(1500.0, 600.0));
        let column = egui::Rangef::new(330.0, 1170.0);
        let ctx = egui::Context::default();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 800.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        paint_top_scroll_scrim(ui.painter(), viewport, column, true, 80.0);
                        paint_bottom_scroll_scrim(ui.painter(), viewport, column, true, 80.0);
                    });
            },
        );
        let meshes: Vec<_> = out
            .shapes
            .into_iter()
            .filter_map(|c| match c.shape {
                egui::Shape::Mesh(m) => Some((*m).clone()),
                _ => None,
            })
            .collect();
        assert_eq!(meshes.len(), 4, "top and bottom fade + shadow");
        for m in &meshes {
            for v in &m.vertices {
                assert!(
                    v.pos.x >= column.min - SCRIM_COLUMN_MARGIN - 0.1
                        && v.pos.x <= column.max + SCRIM_COLUMN_MARGIN + 0.1,
                    "scrim painted into the gutter at x={}",
                    v.pos.x
                );
            }
            let min_x = m
                .vertices
                .iter()
                .map(|v| v.pos.x)
                .fold(f32::INFINITY, f32::min);
            let max_x = m
                .vertices
                .iter()
                .map(|v| v.pos.x)
                .fold(f32::NEG_INFINITY, f32::max);
            assert!(
                min_x <= column.min && max_x >= column.max,
                "scrim must cover the column"
            );
        }
    }

    #[test]
    fn ctrl_f_finds_highlights_and_steps_through_matches() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let msgs: Vec<ChatMessage> = (0..40)
            .map(|i| {
                let text = match i {
                    3 => "the heap is corrupt".to_string(),
                    25 => "user asks about the Heap".to_string(),
                    31 => "heap fixed; heap verified".to_string(),
                    _ => format!("turn {i} says nothing"),
                };
                let role = if i == 25 { "user" } else { "assistant" };
                let mut m = ChatMessage::local(role, &text);
                m.id = (i + 1) as u64;
                m
            })
            .collect();
        let mut frame_no = 0u32;
        let mut run = |events: Vec<egui::Event>, state: &mut StreamState| {
            frame_no += 1;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 400.0))),
                    time: Some(f64::from(frame_no) / 60.0),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                },
            )
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        run(Vec::new(), &mut state);
        run(
            vec![key(egui::Key::F, egui::Modifiers::COMMAND)],
            &mut state,
        );
        assert!(state.find.open, "Ctrl+F opens find");
        run(Vec::new(), &mut state);
        run(vec![egui::Event::Text("HEAP".into())], &mut state);
        assert_eq!(state.find.query, "HEAP", "the query box has focus");
        // Typing jumps to the first match (message 3).
        let out = run(Vec::new(), &mut state);
        assert_eq!(state.find.current, 0);
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|s| s == "1 of 4"), "{texts:?}");
        // Once the jump lands, the matched run is painted with the match background.
        run(Vec::new(), &mut state);
        let out = run(Vec::new(), &mut state);
        let highlighted = out.shapes.iter().any(|c| match &c.shape {
            egui::Shape::Text(ts) => ts.galley.job.sections.iter().any(|sec| {
                sec.format.background == super::super::find::MATCH_BG
                    && ts.galley.job.text[sec.byte_range.clone()].eq_ignore_ascii_case("heap")
            }),
            _ => false,
        });
        let dbg: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) if ts.galley.text().to_lowercase().contains("heap") => {
                    Some(format!(
                        "{:?} {:?}",
                        ts.galley.text(),
                        ts.galley
                            .job
                            .sections
                            .iter()
                            .map(|s| (s.byte_range.clone(), s.format.background))
                            .collect::<Vec<_>>()
                    ))
                }
                _ => None,
            })
            .collect();
        assert!(highlighted, "a match is highlighted: {dbg:?}");

        // Enter steps forward and scrolls to that message; it wraps after the last match.
        for want in [1, 2, 3, 0] {
            run(
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                &mut state,
            );
            assert_eq!(state.find.current, want);
            run(Vec::new(), &mut state);
        }
        // Shift+Enter steps back (wrapping to the last match).
        run(
            vec![key(egui::Key::Enter, egui::Modifiers::SHIFT)],
            &mut state,
        );
        assert_eq!(state.find.current, 3);
        assert!(!state.pin_to_bottom, "jumping unpins the view");
        // Esc closes and stops highlighting.
        run(Vec::new(), &mut state);
        run(
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
            &mut state,
        );
        assert!(!state.find.open);
        assert_eq!(super::super::find::term(&ctx), None);
    }

    /// PageUp / PageDown, Ctrl+Home / Ctrl+End and Alt+Up / Alt+Down move the transcript;
    /// Ctrl+Home / End leave a focused text field's caret alone (#271).
    #[test]
    fn transcript_keys_page_jump_and_step_between_turns() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let msgs: Vec<ChatMessage> = (0..60)
            .map(|i| {
                let role = if i % 2 == 0 { "user" } else { "assistant" };
                let mut m = ChatMessage::local(role, &format!("turn {i} has some text"));
                m.id = (i + 1) as u64;
                m
            })
            .collect();
        let mut field = String::new();
        let mut time = 0.0;
        let mut run = |events: Vec<egui::Event>, state: &mut StreamState, focus_field: bool| {
            time += 1.0 / 60.0;
            let modifiers = events
                .iter()
                .find_map(|e| match e {
                    egui::Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                })
                .unwrap_or_default();
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 400.0))),
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::TopBottomPanel::bottom("field").show(ctx, |ui| {
                        let r = ui.text_edit_singleline(&mut field);
                        if focus_field {
                            r.request_focus();
                        } else {
                            r.surrender_focus();
                        }
                    });
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                },
            );
        };
        let key = |key, modifiers| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }]
        };
        for _ in 0..6 {
            run(Vec::new(), &mut state, false);
        }
        let max = state.max_offset();
        assert!(max > 1000.0, "a long transcript: {max}");
        assert!((state.last_offset - max).abs() < 2.0, "starts at the tail");
        let settle =
            |state: &mut StreamState,
             run: &mut dyn FnMut(Vec<egui::Event>, &mut StreamState, bool)| {
                for _ in 0..3 {
                    run(Vec::new(), state, false);
                }
            };

        run(
            key(egui::Key::PageUp, egui::Modifiers::NONE),
            &mut state,
            false,
        );
        settle(&mut state, &mut run);
        let page = max - state.last_offset;
        assert!(
            page > 200.0 && page < state.last_viewport_h,
            "one page up: {page}"
        );
        assert!(!state.pin_to_bottom);

        run(
            key(egui::Key::PageDown, egui::Modifiers::NONE),
            &mut state,
            false,
        );
        settle(&mut state, &mut run);
        assert!(state.pin_to_bottom, "PageDown to the end pins again");
        assert!((state.last_offset - state.max_offset()).abs() < 2.0);

        run(
            key(egui::Key::Home, egui::Modifiers::COMMAND),
            &mut state,
            false,
        );
        settle(&mut state, &mut run);
        assert!(state.last_offset < 1.0, "Ctrl+Home: the top");

        // Alt+Down steps to the next prompt; Alt+Up back.
        run(
            key(egui::Key::ArrowDown, egui::Modifiers::ALT),
            &mut state,
            false,
        );
        settle(&mut state, &mut run);
        let second = state.last_offset;
        assert!(second > 10.0, "Alt+Down moved to the next prompt: {second}");
        run(
            key(egui::Key::ArrowDown, egui::Modifiers::ALT),
            &mut state,
            false,
        );
        settle(&mut state, &mut run);
        assert!(state.last_offset > second + 10.0, "and on");
        run(
            key(egui::Key::ArrowUp, egui::Modifiers::ALT),
            &mut state,
            false,
        );
        settle(&mut state, &mut run);
        assert!(
            (state.last_offset - second).abs() < 2.0,
            "Alt+Up comes back: {}",
            state.last_offset
        );

        run(
            key(egui::Key::End, egui::Modifiers::COMMAND),
            &mut state,
            false,
        );
        settle(&mut state, &mut run);
        assert!(state.pin_to_bottom && (state.last_offset - state.max_offset()).abs() < 2.0);

        // While a text field has focus, Ctrl+Home is the field's, not the transcript's.
        run(Vec::new(), &mut state, true);
        run(
            key(egui::Key::Home, egui::Modifiers::COMMAND),
            &mut state,
            true,
        );
        for _ in 0..3 {
            run(Vec::new(), &mut state, true);
        }
        assert!(
            state.pin_to_bottom,
            "typing: Ctrl+Home leaves the transcript alone"
        );
        // PageUp still pages while typing.
        run(
            key(egui::Key::PageUp, egui::Modifiers::NONE),
            &mut state,
            true,
        );
        for _ in 0..3 {
            run(Vec::new(), &mut state, true);
        }
        assert!(!state.pin_to_bottom);
    }

    #[test]
    fn middle_click_autoscrolls_up_from_the_pinned_tail() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let msgs: Vec<ChatMessage> = (0..60)
            .map(|i| {
                let mut m = ChatMessage::local("assistant", &format!("turn {i} has some text"));
                m.id = (i + 1) as u64;
                m
            })
            .collect();
        let mut time = 0.0;
        let mut run = |events: Vec<egui::Event>, state: &mut StreamState| {
            time += 1.0 / 60.0;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 400.0))),
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                },
            );
        };
        for _ in 0..4 {
            run(Vec::new(), &mut state);
        }
        assert!(state.pin_to_bottom);
        let bottom = state.last_offset;
        let anchor = Pos2::new(400.0, 250.0);
        let mid = |pressed| egui::Event::PointerButton {
            pos: anchor,
            button: egui::PointerButton::Middle,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run(vec![egui::Event::PointerMoved(anchor)], &mut state);
        run(vec![mid(true)], &mut state);
        run(vec![mid(false)], &mut state);
        run(
            vec![egui::Event::PointerMoved(anchor - Vec2::new(0.0, 90.0))],
            &mut state,
        );
        for _ in 0..30 {
            run(Vec::new(), &mut state);
        }
        assert!(state.autoscrolling);
        assert!(
            state.last_offset < bottom - 100.0,
            "scrolled up from the tail: {bottom} -> {}",
            state.last_offset
        );
        assert!(!state.pin_to_bottom);
    }

    #[test]
    fn the_file_index_is_scanned_off_the_ui_thread() {
        let dir = std::env::temp_dir().join(format!("petard-fidx-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "").unwrap();
        let ctx = egui::Context::default();
        let mut state = StreamState::default();
        state.sync_workspace_root(Some(dir.clone()));
        // The first call only starts the scan.
        state.refresh_file_index(&ctx);
        assert!(state.file_index_scan.is_some());
        let t0 = Instant::now();
        while state.file_index().is_none() && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
            state.refresh_file_index(&ctx);
        }
        let idx = state.file_index().expect("index arrives");
        assert!(idx.resolve_file("src/lib.rs").is_some());
        assert!(state.file_index_scan.is_none());
        // A fresh index is not rescanned.
        state.refresh_file_index(&ctx);
        assert!(state.file_index_scan.is_none());
        // A project switch drops the old index and the scan for the old root.
        state.sync_workspace_root(None);
        state.refresh_file_index(&ctx);
        assert!(state.file_index().is_none() && state.file_index_scan.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn middle_click_on_a_chip_queues_it_without_autoscrolling() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = StreamState::default();
        let msgs: Vec<ChatMessage> = (0..60)
            .map(|i| {
                let mut m = ChatMessage::local("assistant", &format!("turn {i} wrote op-0012"));
                m.id = (i + 1) as u64;
                m
            })
            .collect();
        let mut time = 0.0;
        let mut run = |events: Vec<egui::Event>, state: &mut StreamState| {
            time += 1.0 / 60.0;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 400.0))),
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                },
            )
        };
        let mut last = None;
        for _ in 0..4 {
            last = Some(run(Vec::new(), &mut state));
        }
        assert!(state.pin_to_bottom);
        let bottom = state.last_offset;
        // The last op chip drawn (lowest on screen, inside the view).
        let chip = last
            .unwrap()
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Rect(r) if r.fill == palette::VIOLET_TINT => Some(r.rect.center()),
                _ => None,
            })
            .rfind(|p| p.y > 40.0 && p.y < 360.0)
            .expect("an op chip in view");
        let mid = |pressed| egui::Event::PointerButton {
            pos: chip,
            button: egui::PointerButton::Middle,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run(vec![egui::Event::PointerMoved(chip)], &mut state);
        run(vec![mid(true)], &mut state);
        run(vec![mid(false)], &mut state);
        assert_eq!(
            state.take_background_links(),
            vec![StreamDeepLink::ConsoleOp {
                op_id: "op-0012".into(),
                tool: String::new(),
            }]
        );
        run(
            vec![egui::Event::PointerMoved(chip - Vec2::new(0.0, 120.0))],
            &mut state,
        );
        for _ in 0..20 {
            run(Vec::new(), &mut state);
        }
        assert!(!state.autoscrolling);
        assert!((state.last_offset - bottom).abs() < 1.0);
        assert!(state.pin_to_bottom);
    }

    fn rewind_thread() -> Vec<ChatMessage> {
        [
            (1, "user", "first prompt"),
            (2, "assistant", "first answer"),
            (3, "user", "second prompt"),
            (4, "assistant", "second answer"),
        ]
        .into_iter()
        .map(|(id, role, text)| {
            let mut m = ChatMessage::local(role, text);
            m.id = id;
            m.status = (role == "assistant").then(|| "final".into());
            m
        })
        .collect()
    }

    #[test]
    fn retry_targets_only_a_finished_last_turn() {
        let msgs = rewind_thread();
        assert_eq!(retry_target(&msgs), Some((4, 3)));
        let mut running = msgs.clone();
        running[3].status = Some("running".into());
        assert_eq!(retry_target(&running), None, "not while it runs");
        assert_eq!(retry_target(&msgs[..3]), None, "no response yet");
        let mut steer = msgs.clone();
        steer[2].status = Some("steer".into());
        assert_eq!(
            retry_target(&steer),
            Some((4, 1)),
            "a steer is not a prompt: Retry reruns the one before it"
        );
        let mut review = msgs.clone();
        review[2].status = Some("review".into());
        assert_eq!(
            retry_target(&review),
            None,
            "Retry would cut the review feedback after the prompt"
        );
        assert!(
            !is_rewindable(&review[2]),
            "no Edit pencil on review feedback"
        );
        assert_eq!(rewind_floor(&review), 3, "prompts up to it stay put");
        let mut approved = msgs.clone();
        let mut note = ChatMessage::local("system", "Approved");
        note.id = 5;
        note.status = Some("review".into());
        approved.insert(3, note);
        assert_eq!(
            rewind_floor(&approved),
            5,
            "an Approve note is a review record too"
        );
        assert_eq!(rewind_floor(&msgs), 0);
        // A prompt after the feedback can be retried again.
        let mut later = review.clone();
        for (id, role, status) in [(5, "user", None), (6, "assistant", Some("final"))] {
            let mut m = ChatMessage::local(role, "after review");
            m.id = id;
            m.status = status.map(str::to_string);
            later.push(m);
        }
        assert_eq!(retry_target(&later), Some((6, 5)));
        let mut local = msgs.clone();
        local[2].id = 0;
        assert_eq!(
            retry_target(&local),
            None,
            "the host has not recorded it yet"
        );
        let mut worker = msgs;
        worker[2].agent_id = "researcher-1".into();
        assert_eq!(retry_target(&worker), None);
    }

    /// Retry on the last response and Edit on a prompt (#269) send a `Resend`; Esc or Cancel
    /// leave the prompt as it was; nothing is offered while a turn runs.
    #[test]
    fn retry_and_edit_resend_a_prompt() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let msgs = rewind_thread();
        let mut state = StreamState {
            rewind_ready: true,
            ..Default::default()
        };
        let frame = |state: &mut StreamState, events: Vec<egui::Event>| {
            let t = Tokens::default();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            &t,
                            "s",
                            &msgs,
                            StreamGeom {
                                col_w: 760.0,
                                side_pad: 50.0,
                            },
                            state,
                        );
                    });
                },
            );
            let mut found: Vec<(String, Pos2)> = out
                .platform_output
                .accesskit_update
                .as_ref()
                .map(|u| {
                    u.nodes
                        .iter()
                        .filter_map(|(_, n)| {
                            let b = n.bounds()?;
                            let c = Pos2::new(
                                ((b.x0 + b.x1) / 2.0) as f32,
                                ((b.y0 + b.y1) / 2.0) as f32,
                            );
                            Some((n.label()?.to_string(), c))
                        })
                        .collect()
                })
                .unwrap_or_default();
            // Painted text too: kit buttons and notes carry no accessible label.
            found.extend(out.shapes.iter().filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.pos + ts.galley.rect.center().to_vec2(),
                )),
                _ => None,
            }));
            found.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
            found
        };
        let click = |pos: Pos2| {
            let ev = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            vec![
                vec![egui::Event::PointerMoved(pos), ev(true)],
                vec![ev(false)],
            ]
        };
        let key = |key, modifiers| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }]
        };
        let all = |found: &[(String, Pos2)], label: &str| -> Vec<Pos2> {
            found
                .iter()
                .filter(|(l, _)| l == label)
                .map(|(_, p)| *p)
                .collect()
        };
        const RETRY: &str = "Retry: run the prompt again";
        const EDIT: &str = "Edit and resend this prompt";

        frame(&mut state, vec![]);
        let found = frame(&mut state, vec![]);
        let retry = all(&found, RETRY);
        assert_eq!(retry.len(), 1, "Retry sits on the last response only");
        assert!(retry[0].y > all(&found, "second answer").first().map_or(0.0, |p| p.y) - 1.0);
        assert_eq!(all(&found, EDIT).len(), 2, "every prompt can be edited");
        for e in click(retry[0]) {
            frame(&mut state, e);
        }
        assert_eq!(
            state.take_pending_actions(),
            [StreamAction::Resend {
                rewind_to: 3,
                message: None
            }]
        );

        // Edit the first prompt: Shift+Enter breaks the line, Enter sends.
        let edit = all(&found, EDIT)[0];
        for e in click(edit) {
            frame(&mut state, e);
        }
        assert_eq!(state.editing.as_ref().map(|e| e.id), Some(1));
        frame(&mut state, vec![]);
        frame(&mut state, vec![]);
        frame(&mut state, key(egui::Key::A, egui::Modifiers::COMMAND));
        frame(&mut state, vec![egui::Event::Text("uno".into())]);
        frame(&mut state, key(egui::Key::Enter, egui::Modifiers::SHIFT));
        frame(&mut state, vec![egui::Event::Text("dos".into())]);
        assert_eq!(state.editing.as_ref().unwrap().draft, "uno\ndos");
        assert!(state.take_pending_actions().is_empty());
        let found = frame(&mut state, vec![]);
        assert!(
            found
                .iter()
                .any(|(l, _)| l.starts_with("Replaces this prompt and the 3 messages")),
            "the editor says what the resend drops"
        );
        frame(&mut state, key(egui::Key::Enter, egui::Modifiers::NONE));
        assert_eq!(
            state.take_pending_actions(),
            [StreamAction::Resend {
                rewind_to: 1,
                message: Some("uno\ndos".into())
            }]
        );
        assert!(state.editing.is_none());

        // Esc, and the Cancel button, leave it unsent.
        for e in click(edit) {
            frame(&mut state, e);
        }
        frame(&mut state, vec![]);
        frame(&mut state, vec![]);
        frame(&mut state, key(egui::Key::Escape, egui::Modifiers::NONE));
        assert!(state.editing.is_none(), "Esc cancels");
        for e in click(edit) {
            frame(&mut state, e);
        }
        let found = frame(&mut state, vec![]);
        for e in click(all(&found, "Cancel")[0]) {
            frame(&mut state, e);
        }
        assert!(state.editing.is_none(), "Cancel cancels");
        assert!(state.take_pending_actions().is_empty());

        // A running turn takes both away, and closes an open editor.
        state.editing = Some(PromptEdit::of(&msgs[0]));
        state.rewind_ready = false;
        let found = frame(&mut state, vec![]);
        assert!(all(&found, RETRY).is_empty() && all(&found, EDIT).is_empty());
        assert!(state.editing.is_none());
    }
}
