// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Custom 40 pt flat dark-neon titlebar for Petard.
//!
//! Layout (left / center / right):
//! - Left: menu button, sidebar toggle (Workspace only), then the project name and
//!   the current repository (`owner/repo · branch`); each copies on click.
//! - Center: the app icon in front of the name `Petard`. Sandbox and live status are icon and dot only, parked
//!   just left of the right-hand tools. Model name is not painted.
//! - Right: Settings gear, `panel-right` Review toggle (with unseen-proposed purple dot), and
//!   flush 46 x 40 Windows caption buttons.

use crate::brand;
use crate::bus::BusState;
use crate::dock::{self, DockTab};
use crate::icons;
use crate::ir_graph::IrFeedState;
use crate::review::ReviewMode;
use crate::theme::{Tokens, CAPTION_BTN_W, ITEM_GAP, MIN_DRAG_GAP, TITLEBAR_H, TOOL_BTN};
use crate::StatusSnapshot;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, StrokeKind,
    TextureHandle, Ui, Vec2, ViewportCommand,
};

/// Responsive width tier for the titlebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Full,
    Compact,
    Narrow,
}

/// Pure responsive tier mapping (`< 900` Narrow, `900..1280` Compact, `>= 1280` Full).
pub fn tier(width: f32) -> Tier {
    if width < 900.0 {
        Tier::Narrow
    } else if width < 1280.0 {
        Tier::Compact
    } else {
        Tier::Full
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxState {
    GuardOn,
    GuardOff,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Live,
    Reconnecting,
    DirectHost,
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitlebarAction {
    ToggleAppMenu,
    ToggleSidebar,
    /// Editor page history (`crate::nav_history`).
    NavBack,
    NavForward,
    /// A dock tab's title-bar button (#294): opens the dock on that tab, or closes it when
    /// that tab is already showing.
    ToggleDockTab(DockTab),
    OpenSettings,
    OpenConnectionSettings,
    CopyDiagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceBadge {
    Local,
    Git,
    Ssh,
    Github,
}

impl SourceBadge {
    /// Host project `kind`; sandbox chat projects carry no badge.
    pub fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "local" | "upload" => Some(Self::Local),
            "clone" | "git" => Some(Self::Git),
            "ssh" => Some(Self::Ssh),
            "github" => Some(Self::Github),
            _ => None,
        }
    }

    /// Badge text kept for tests. The titlebar paints a GitHub mark instead.
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "LOCAL",
            Self::Git => "GIT",
            Self::Ssh => "SSH",
            Self::Github => "GITHUB",
        }
    }

    /// Human wording for tooltips.
    pub fn display(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Git => "Git",
            Self::Ssh => "SSH",
            Self::Github => "GitHub",
        }
    }
}

/// Active project identity shown at the left of the titlebar (click copies the workspace path).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectInfo {
    pub name: String,
    pub id: String,
    pub workspace_path: Option<String>,
    pub origin: Option<String>,
}

impl ProjectInfo {
    pub fn display_name(&self) -> Option<&str> {
        let name = self.name.trim();
        if !name.is_empty() {
            Some(name)
        } else {
            let id = self.id.trim();
            (!id.is_empty()).then_some(id)
        }
    }

    pub fn copy_value(&self) -> Option<&str> {
        if let Some(p) = self
            .workspace_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(p)
        } else {
            self.display_name()
        }
    }

    pub fn origin_label(&self) -> Option<String> {
        let raw = self.origin.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        let label = match raw.to_ascii_lowercase().as_str() {
            "local" => "Local".to_string(),
            "git" => "Git".to_string(),
            "ssh" => "SSH".to_string(),
            "github" => "GitHub".to_string(),
            "upload" => "Upload".to_string(),
            "chat" => "Chat".to_string(),
            _ => raw.to_string(),
        };
        Some(label)
    }

    pub fn tooltip_text(&self) -> String {
        let Some(display) = self.display_name() else {
            return String::new();
        };
        let mut lines = vec![display.to_string()];
        let id = self.id.trim();
        if !id.is_empty() && id != display {
            lines.push(format!("Project ID: {id}"));
        }
        let path = self
            .workspace_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = path {
            lines.push(format!("Path: {p}"));
        }
        if let Some(src) = self.origin_label() {
            lines.push(format!("Source: {src}"));
        }
        if path.is_some() {
            lines.push("Click to copy workspace path".to_string());
        } else {
            lines.push("Click to copy project name".to_string());
        }
        lines.join("\n")
    }
}

/// Repository indicator next to the project name: `owner/repo` from the clone URL plus branch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoInfo {
    /// `owner/repo` (or the last path segment for non-hosted remotes).
    pub slug: Option<String>,
    pub branch: Option<String>,
    /// Sanitized clone URL / origin as reported by the host.
    pub source: Option<String>,
}

impl RepoInfo {
    pub fn from_host(source: Option<&str>, branch: Option<&str>) -> Option<Self> {
        let source = source.map(str::trim).filter(|s| !s.is_empty());
        let branch = branch
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let slug = source.and_then(repo_slug);
        if slug.is_none() && branch.is_none() {
            return None;
        }
        Some(Self {
            slug,
            branch,
            source: source.map(str::to_string),
        })
    }

    /// Painted label: `owner/repo · branch`, or whichever part is known.
    pub fn label(&self) -> String {
        match (&self.slug, &self.branch) {
            (Some(s), Some(b)) => format!("{s} \u{00B7} {b}"),
            (Some(s), None) => s.clone(),
            (None, Some(b)) => b.clone(),
            (None, None) => String::new(),
        }
    }

    pub fn tooltip_text(&self, badge: Option<SourceBadge>) -> String {
        let mut lines = Vec::new();
        if let Some(slug) = &self.slug {
            lines.push(format!("Repository: {slug}"));
        }
        if let Some(src) = &self.source {
            lines.push(format!("Remote: {src}"));
        }
        if let Some(b) = &self.branch {
            lines.push(format!("Branch: {b}"));
        }
        if let Some(badge) = badge {
            lines.push(format!("Source: {}", badge.display()));
        }
        lines.push(if self.source.is_some() {
            "Click to copy remote URL".to_string()
        } else {
            "Click to copy branch name".to_string()
        });
        lines.join("\n")
    }

    pub fn copy_value(&self) -> Option<&str> {
        self.source.as_deref().or(self.branch.as_deref())
    }
}

/// `owner/repo` from `https://host/owner/repo(.git)`, `git@host:owner/repo.git`, or
/// `ssh://git@host/owner/repo`; the last path segment for anything else (upload names, paths).
pub fn repo_slug(source: &str) -> Option<String> {
    let s = source.trim().trim_end_matches('/');
    let path = if let Some((_, rest)) = s.split_once("://") {
        rest.split_once('/').map(|(_, p)| p).unwrap_or("")
    } else if let Some((host, rest)) = s.split_once(':') {
        if host.contains('@') || host.contains('.') {
            rest
        } else {
            s
        }
    } else {
        s
    };
    let segs: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let clean = |seg: &str| seg.trim_end_matches(".git").to_string();
    match segs.as_slice() {
        [] => None,
        [one] => Some(clean(one)).filter(|v| !v.is_empty()),
        [.., owner, repo] if s.contains("://") || s.contains('@') => {
            Some(format!("{owner}/{}", clean(repo)))
        }
        [.., last] => Some(clean(last)).filter(|v| !v.is_empty()),
    }
}

/// Entry breadcrumb text.
pub const ENTRY_CRUMB: &str = "Start";
pub const ENTRY_REVIEW_TOOLTIP: &str = "Open a project to use the side panel";

#[derive(Debug, Clone)]
pub struct TitlebarModel {
    pub project_name: String,
    pub project_meta: Option<String>,
    pub project_tooltip: String,
    pub has_project: bool,
    /// Project source (`LOCAL`, `GIT`, `SSH`, `GITHUB`). Not painted; named in the repo tooltip.
    pub source_badge: Option<SourceBadge>,
    /// Project identity painted at the left of the bar (Workspace only).
    pub project: Option<ProjectInfo>,
    /// Current repository + branch indicator painted after the project name.
    pub repo: Option<RepoInfo>,
    /// Entry screen: no sidebar toggle, passive `Start` breadcrumb, Review toggle disabled.
    pub entry: bool,
    pub menu_open: bool,

    pub sandbox_state: SandboxState,
    /// Sandbox wording: the first line of the sandbox tooltip. The bar paints the icon only.
    #[allow(dead_code)]
    pub sandbox_label_full: String,
    #[allow(dead_code)]
    pub sandbox_label_compact: String,
    pub guard_mismatch: bool,
    pub sandbox_tooltip: String,

    pub connection_state: ConnectionState,
    /// Connection wording: the first line of the connection tooltip. The bar paints the icon only.
    #[allow(dead_code)]
    pub connection_label_full: String,
    #[allow(dead_code)]
    pub connection_label_compact: String,
    pub connection_tooltip: String,

    pub nav_expanded: bool,
    /// Page history has somewhere to go (Workspace only).
    pub nav_can_back: bool,
    pub nav_can_forward: bool,
    pub review_open: bool,
    pub review_unseen_pulse: bool,
    /// The tab the open dock shows.
    pub dock_active: DockTab,
    /// The Context tab's near-limit dot (#266).
    pub context_near_limit: bool,
    /// A terminal session waits for input (#293).
    pub terminal_waiting: bool,
}

impl TitlebarModel {
    pub fn from_state(
        snap: &StatusSnapshot,
        ir_feed: &IrFeedState,
        bus: &BusState,
        review_mode: ReviewMode,
        unseen_proposed_pulse: bool,
        nav_collapsed: bool,
    ) -> Self {
        let host = snap.host.as_ref();
        let reachable = snap.error.is_none() && host.is_some();

        let source_badge = host
            .and_then(|h| h.project.as_ref())
            .and_then(|p| SourceBadge::from_kind(&p.kind));

        let host_project = host.and_then(|h| h.project.as_ref());
        let project = host_project.map(|hp| ProjectInfo {
            name: hp.name.clone(),
            id: hp.id.clone(),
            workspace_path: Some(hp.workspace_path.trim())
                .filter(|p| !p.is_empty())
                .map(str::to_string),
            origin: Some(hp.kind.trim())
                .filter(|k| !k.is_empty())
                .map(str::to_string),
        });
        // The repository is the origin petard-host recorded (#1031), not the project's own
        // `source`, which the agent can write: with no record, no repository is named.
        let recorded = host.and_then(|h| h.fetch_origin.as_deref());
        let repo =
            host_project.and_then(|hp| RepoInfo::from_host(recorded, hp.git_branch.as_deref()));

        // Project identity.
        let (has_project, project_name, project_meta, project_tooltip) =
            if let Some(proj) = host.and_then(|h| h.project.as_ref()) {
                let name = if proj.name.is_empty() {
                    proj.id.clone()
                } else {
                    proj.name.clone()
                };
                let meta_parts: Vec<&str> = [proj.kind.as_str(), proj.toolchain.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                let meta = if meta_parts.is_empty() {
                    None
                } else {
                    Some(meta_parts.join(" - "))
                };
                let session = host
                    .map(|h| h.session_id.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("-");
                let mut tip_lines = Vec::new();
                if !proj.id.is_empty() {
                    tip_lines.push(format!("Project ID: {}", proj.id));
                }
                if !proj.workspace_path.is_empty() {
                    tip_lines.push(format!("Workspace: {}", proj.workspace_path));
                }
                if !proj.mount_status.is_empty() {
                    tip_lines.push(format!("Mount: {}", proj.mount_status));
                }
                tip_lines.push(format!("Session: {session}"));
                (true, name, meta, tip_lines.join("\n"))
            } else {
                let session = host
                    .map(|h| h.session_id.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("-");
                (
                    false,
                    "No project".into(),
                    None,
                    format!("No active project\nSession: {session}"),
                )
            };

        // Sandbox & host guard (same facts as the Entry readiness pill).
        let guard = crate::readiness::guard_info(snap, ir_feed);
        let backend_label = guard.backend_label();
        let health_guard = guard.health_guard.as_deref();
        let run_guard = guard.run_guard.as_deref();
        let guard_mismatch = guard.guard_mismatch;
        let effective_guard = guard.effective_guard.as_deref();
        let guard_is_on = guard.guard_on;

        let (sandbox_state, sandbox_label_full, sandbox_label_compact) = if !reachable {
            (
                SandboxState::Unreachable,
                "sandbox unreachable".into(),
                "unreachable".into(),
            )
        } else if guard_is_on && guard_mismatch {
            // The dot is yellow, so the tooltip's first line names the mismatch, not "on".
            (
                SandboxState::GuardOn,
                format!("{backend_label} - guard mismatch"),
                "guard mismatch".into(),
            )
        } else if guard_is_on {
            (
                SandboxState::GuardOn,
                format!("{backend_label} - guard on"),
                "guard on".into(),
            )
        } else {
            (
                SandboxState::GuardOff,
                format!("{backend_label} - guard off"),
                "guard off".into(),
            )
        };

        let control_mcp = host
            .map(|h| h.control.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let live_targets = host
            .and_then(|h| h.run.as_ref())
            .map(|r| r.live_targets)
            .unwrap_or(0);
        let mut sb_lines = vec![
            format!("Sandbox: {sandbox_label_full}"),
            format!("Backend: {backend_label} (PETARD_SANDBOX)"),
            format!(
                "Host guard: {} (host-only debug routes require the stack token)",
                effective_guard.unwrap_or("unknown")
            ),
            format!("Control MCP: {control_mcp}"),
            format!("Live targets: {live_targets}"),
        ];
        if guard_mismatch {
            sb_lines.push(format!(
                "Warning: /health guard ({}) differs from status.run.guard ({})",
                health_guard.unwrap_or("?"),
                run_guard.unwrap_or("?")
            ));
        }
        let sandbox_tooltip = sb_lines.join("\n");

        // Connection state.
        let is_direct_host = snap.source.starts_with("host");
        let model_name = host
            .map(|h| h.model.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        let (connection_state, connection_label_full, connection_label_compact) = if !reachable {
            (ConnectionState::Offline, "Offline".into(), "Offline".into())
        } else if is_direct_host {
            (
                ConnectionState::DirectHost,
                "Direct host".into(),
                "Direct host".into(),
            )
        } else if bus.connected {
            // The model name stays in the hover tooltip only. The bar paints a dot.
            (ConnectionState::Live, "Live".into(), "Live".into())
        } else {
            (
                ConnectionState::Reconnecting,
                "Reconnecting".into(),
                "Reconnecting".into(),
            )
        };

        let latency_str = snap
            .surface_latency_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "-".into());
        let ws_str = if bus.connected {
            "connected"
        } else {
            "reconnecting"
        };
        let provider = host
            .map(|h| h.provider.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let model = if model_name.is_empty() {
            "-"
        } else {
            model_name
        };
        let fast_model = host
            .map(|h| h.fast_model.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let reasoning = host
            .map(|h| h.reasoning_effort.trim())
            .filter(|s| !s.is_empty());
        let ready = host.map(|h| h.provider_ready).unwrap_or(false);
        let provider_line = match reasoning {
            Some(effort) => {
                format!("Provider: {provider} / {model} (fast: {fast_model}, reasoning: {effort})")
            }
            None => format!("Provider: {provider} / {model} (fast: {fast_model})"),
        };
        let mut conn_lines = vec![
            format!("Connection: {connection_label_full}"),
            format!(
                "Surface: {} ({latency_str})",
                crate::endpoints::current().surface_base()
            ),
            format!("WebSocket: {ws_str}"),
            provider_line,
            format!("Provider ready: {}", if ready { "yes" } else { "no" }),
        ];
        let last_err = snap
            .error
            .as_deref()
            .or_else(|| host.and_then(|h| h.last_error.as_deref()))
            .filter(|s| !s.is_empty());
        if let Some(err) = last_err {
            let truncated: String = err.chars().take(200).collect();
            conn_lines.push(format!("Last error: {truncated}"));
        }
        let connection_tooltip = conn_lines.join("\n");

        let review_open = review_mode != ReviewMode::Collapsed;
        let review_unseen_pulse = !review_open && unseen_proposed_pulse;

        Self {
            project_name,
            project_meta,
            project_tooltip,
            has_project,
            source_badge,
            project,
            repo,
            entry: false,
            menu_open: false,
            sandbox_state,
            sandbox_label_full,
            sandbox_label_compact,
            guard_mismatch,
            sandbox_tooltip,
            connection_state,
            connection_label_full,
            connection_label_compact,
            connection_tooltip,
            nav_expanded: !nav_collapsed,
            nav_can_back: false,
            nav_can_forward: false,
            review_open,
            review_unseen_pulse,
            dock_active: DockTab::Review,
            context_near_limit: false,
            terminal_waiting: false,
        }
    }

    /// The sandbox icon's attention dot: none while the guard is on and consistent.
    pub fn sandbox_badge(&self) -> Option<StatusBadge> {
        match self.sandbox_state {
            SandboxState::GuardOn if !self.guard_mismatch => None,
            SandboxState::GuardOn | SandboxState::GuardOff => Some(StatusBadge::Warn),
            SandboxState::Unreachable => Some(StatusBadge::Error),
        }
    }

    /// The connection icon's attention dot: none while the surface link is live.
    pub fn connection_badge(&self) -> Option<StatusBadge> {
        match self.connection_state {
            ConnectionState::Live => None,
            ConnectionState::Reconnecting | ConnectionState::DirectHost => Some(StatusBadge::Warn),
            ConnectionState::Offline => Some(StatusBadge::Error),
        }
    }

    /// Entry mode: the host may still report a project, but the window shows none.
    pub fn on_entry(mut self) -> Self {
        self.entry = true;
        self.has_project = false;
        self.project_name = ENTRY_CRUMB.into();
        self.project_meta = None;
        self.source_badge = None;
        self.project = None;
        self.repo = None;
        self.project_tooltip = "No project open".into();
        self.review_open = false;
        self.review_unseen_pulse = false;
        self
    }
}

/// Left padding before the menu button.
const MENU_PAD: f32 = 8.0;

/// Square slot for the app icon, in front of the centered `Petard` name.
const LOGO_SLOT: f32 = brand::TITLEBAR_LOGO_HEIGHT_PT;
/// Space between the app icon and the `Petard` name.
const LOGO_GAP: f32 = 6.0;

/// Hit rect of the app menu trigger (28 x 28), the first item on the left.
pub fn menu_trigger_rect(bar: Rect) -> Rect {
    let menu_left = bar.left() + MENU_PAD;
    Rect::from_center_size(
        Pos2::new(menu_left + TOOL_BTN * 0.5, bar.center().y),
        Vec2::splat(TOOL_BTN),
    )
}

/// Computed visibility and width budget for a given window width, guaranteeing `MIN_DRAG_GAP`.
#[derive(Debug, Clone, PartialEq)]
pub struct TitlebarLayout {
    pub tier: Tier,
    pub show_wordmark: bool,
    pub show_project_meta: bool,
    pub project_max_w: f32,
    pub show_sandbox_label: bool,
    pub show_connection_label: bool,
    pub center_chips: bool,
    /// The sandbox and connection icons before Settings; dropped (after the name) only when a
    /// small window at high UI zoom leaves no drag gap otherwise.
    pub show_status_chips: bool,
    pub left_w: f32,
    pub center_w: f32,
    pub right_w: f32,
    pub drag_gap: f32,
}

const TOOL_PAIR_GAP: f32 = 4.0;
/// Space between title-bar groups. Left: app, navigation (sidebar, Back, Forward),
/// project. Right: status, Settings, dock tabs. Buttons inside a group are
/// [`TOOL_PAIR_GAP`] apart.
const GROUP_GAP: f32 = 16.0;

/// One title-bar button per dock tab, in [`DockTab::ALL`] order.
pub const DOCK_TAB_BUTTONS: usize = DockTab::ALL.len();

/// Fixed right-zone width: Settings (28), a group gap, the dock tabs (28 each, 4 apart), 8,
/// then 3 caption buttons.
pub const RIGHT_ZONE_W: f32 = TOOL_BTN
    + GROUP_GAP
    + TOOL_BTN * DOCK_TAB_BUTTONS as f32
    + TOOL_PAIR_GAP * (DOCK_TAB_BUTTONS as f32 - 1.0)
    + ITEM_GAP
    + CAPTION_BTN_W * 3.0;

/// Right-zone hit rects, left to right: `[Settings] [dock tabs...] [min][max][close]`.
/// The order is the same in every tier; only the left and center zones shrink.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RightZone {
    pub settings: Rect,
    /// One button per dock tab (#294), in [`DockTab::ALL`] order.
    pub dock_tabs: [Rect; DOCK_TAB_BUTTONS],
    pub minimize: Rect,
    pub maximize: Rect,
    pub close: Rect,
}

pub fn right_zone_rects(bar: Rect) -> RightZone {
    let caption = |right: f32| {
        Rect::from_min_size(
            Pos2::new(right - CAPTION_BTN_W, bar.top()),
            Vec2::new(CAPTION_BTN_W, TITLEBAR_H),
        )
    };
    let close = caption(bar.right());
    let maximize = caption(close.left());
    let minimize = caption(maximize.left());
    let cy = bar.center().y;
    let dock_tabs: [Rect; DOCK_TAB_BUTTONS] = std::array::from_fn(|i| {
        let from_right = (DOCK_TAB_BUTTONS - 1 - i) as f32;
        Rect::from_center_size(
            Pos2::new(
                minimize.left()
                    - ITEM_GAP
                    - TOOL_BTN * 0.5
                    - from_right * (TOOL_BTN + TOOL_PAIR_GAP),
                cy,
            ),
            Vec2::splat(TOOL_BTN),
        )
    });
    let settings = Rect::from_center_size(
        Pos2::new(dock_tabs[0].left() - GROUP_GAP - TOOL_BTN * 0.5, cy),
        Vec2::splat(TOOL_BTN),
    );
    RightZone {
        settings,
        dock_tabs,
        minimize,
        maximize,
        close,
    }
}

/// Width of the icon cluster on the left: the menu, then (Workspace only) the navigation
/// group: sidebar toggle, Back and Forward.
fn left_cluster_w(entry: bool) -> f32 {
    let mut w = MENU_PAD + TOOL_BTN;
    if !entry {
        w += GROUP_GAP + TOOL_BTN * 3.0 + TOOL_PAIR_GAP * 2.0;
    }
    w
}

/// The centered app icon and `Petard` name (6 characters at 14 pt, about 0.56 em each).
const WORDMARK_W: f32 = LOGO_SLOT + LOGO_GAP + 6.0 * 14.0 * 0.56;
/// The sandbox + connection icon pair and the group gap before Settings.
const STATUS_PAIR_W: f32 = TOOL_BTN + TOOL_PAIR_GAP + TOOL_BTN + GROUP_GAP;

/// Upper bound for the project + repo identity cluster.
const PROJECT_CLUSTER_MAX_W: f32 = 460.0;

/// Computes the titlebar width budget. The name stays centered, so the drag gap is whatever
/// remains around that name and the icon clusters.
pub fn compute_layout(model: &TitlebarModel, total_w: f32) -> TitlebarLayout {
    let t = tier(total_w);
    let right_w = RIGHT_ZONE_W;
    let left_w = left_cluster_w(model.entry);
    let free_with =
        |center_w: f32, chips_w: f32| total_w - left_w - center_w - chips_w - right_w - 16.0;
    // The window's minimum size follows UI zoom, but the bar can still be narrower for a
    // moment (or on a small screen): the centered name goes first, then the status pair,
    // so there is always somewhere to drag the window (#984).
    let show_wordmark = free_with(WORDMARK_W, STATUS_PAIR_W) >= MIN_DRAG_GAP;
    let center_w = if show_wordmark { WORDMARK_W } else { 0.0 };
    let show_status_chips = free_with(center_w, STATUS_PAIR_W) >= MIN_DRAG_GAP;
    let chips_w = if show_status_chips {
        STATUS_PAIR_W
    } else {
        0.0
    };
    let free = free_with(center_w, chips_w).max(0.0);
    // The identity cluster only borrows what is left after the drag gap floor, and never
    // crosses into the centered wordmark.
    let half_left = (total_w * 0.5 - center_w * 0.5 - 12.0 - left_w - GROUP_GAP).max(0.0);
    let project_max_w = if model.project.is_some() || model.repo.is_some() {
        (free - MIN_DRAG_GAP)
            .min(half_left)
            .clamp(0.0, PROJECT_CLUSTER_MAX_W)
    } else {
        0.0
    };
    let drag_gap = free - project_max_w;
    TitlebarLayout {
        tier: t,
        show_wordmark,
        show_project_meta: false,
        project_max_w,
        show_sandbox_label: false,
        show_connection_label: false,
        center_chips: false,
        show_status_chips,
        left_w,
        center_w,
        right_w,
        drag_gap,
    }
}

/// Right-click titlebar item; it closes the app (through the close guard), not the project.
pub const EXIT_MENU_LABEL: &str = "Exit";
pub const EXIT_MENU_SHORTCUT: &str = "Alt+F4";

/// Renders the 40 pt flat dark-neon titlebar and returns any actions triggered this frame.
pub fn show(
    ui: &mut Ui,
    t: &Tokens,
    model: &TitlebarModel,
    logo: &TextureHandle,
    settings_open: bool,
) -> Vec<TitlebarAction> {
    let mut actions = Vec::new();
    let bar_rect = ui.max_rect();
    let layout = compute_layout(model, bar_rect.width());

    let (focused, maximized) = ui.input(|i| {
        let vp = i.viewport();
        (vp.focused != Some(false), vp.maximized.unwrap_or(false))
    });
    let popup_open = ui.ctx().memory(|m| m.any_popup_open()) || settings_open;

    // 1. Register background drag / double-click / context-menu sensor FIRST so interactive
    //    buttons rendered afterward win pointer hit-testing over window drag.
    let bar_resp = ui.interact(
        bar_rect,
        ui.id().with("titlebar_bg"),
        Sense::click_and_drag(),
    );
    if !popup_open {
        if bar_resp.double_clicked() {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
        } else if bar_resp.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }
    let menu_rect = menu_trigger_rect(bar_rect);
    // Takes drags that start on the trigger, so they never reach the window drag sensor.
    ui.interact(menu_rect, ui.id().with("tb_app_menu_drag"), Sense::drag());
    if tool_icon_button(
        ui,
        t,
        menu_rect,
        "tb_app_menu",
        "Menu (Alt+F)",
        model.menu_open,
        focused,
        icons::paint_menu,
    )
    .clicked()
    {
        actions.push(TitlebarAction::ToggleAppMenu);
    }

    crate::shell::themed_context_menu(&bar_resp, |ui| {
        use crate::shell::{
            themed_menu_item as item, themed_menu_separator as separator, MenuItem,
        };
        if item(ui, t, MenuItem::new("Restore").enabled(maximized)) {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Maximized(false));
        }
        if item(ui, t, MenuItem::new("Minimize")) {
            ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        if item(ui, t, MenuItem::new("Maximize").enabled(!maximized)) {
            ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(true));
        }
        separator(ui);
        if item(ui, t, MenuItem::new("Settings").shortcut("Ctrl+,")) {
            actions.push(TitlebarAction::OpenSettings);
        }
        if item(ui, t, MenuItem::new("Copy diagnostics")) {
            actions.push(TitlebarAction::CopyDiagnostics);
        }
        separator(ui);
        if item(
            ui,
            t,
            MenuItem::new(EXIT_MENU_LABEL).shortcut(EXIT_MENU_SHORTCUT),
        ) {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        }
    });

    let active_ink = if focused {
        t.ink
    } else {
        t.muted.gamma_multiply(0.7)
    };

    // 2. Left zone: menu (already hit-tested), sidebar toggle, project + repo.
    let cy = bar_rect.center().y;

    // Groups, 16 pt apart: [menu] [sidebar, Back, Forward] [project, repo].
    let mut x = menu_rect.right();
    if !model.entry {
        x += GROUP_GAP;
        let left_toggle_rect =
            Rect::from_center_size(Pos2::new(x + TOOL_BTN * 0.5, cy), Vec2::splat(TOOL_BTN));
        if tool_icon_button(
            ui,
            t,
            left_toggle_rect,
            "tb_panel_left",
            "Toggle sidebar (Ctrl+B)",
            false,
            focused,
            |p, c, col| icons::panel_toggle(p, c, true, model.nav_expanded, col),
        )
        .clicked()
        {
            actions.push(TitlebarAction::ToggleSidebar);
        }
        x = left_toggle_rect.right();
        for (step, enabled) in [
            (crate::nav_history::NavStep::Back, model.nav_can_back),
            (crate::nav_history::NavStep::Forward, model.nav_can_forward),
        ] {
            x += TOOL_PAIR_GAP;
            let rect =
                Rect::from_center_size(Pos2::new(x + TOOL_BTN * 0.5, cy), Vec2::splat(TOOL_BTN));
            if nav_step_button(ui, t, rect, step, enabled, focused) {
                actions.push(match step {
                    crate::nav_history::NavStep::Back => TitlebarAction::NavBack,
                    crate::nav_history::NavStep::Forward => TitlebarAction::NavForward,
                });
            }
            x = rect.right();
        }
    }
    let left_end_x = if layout.project_max_w > 0.0 {
        paint_identity_cluster(
            ui,
            t,
            model,
            x + GROUP_GAP,
            cy,
            layout.project_max_w,
            focused,
        )
        .unwrap_or(x)
    } else {
        x
    };

    // 3. Right zone: [Settings] [dock tabs...] [min][max][close].
    let RightZone {
        settings: gear_rect,
        dock_tabs: dock_tab_rects,
        minimize: min_rect,
        maximize: max_rect,
        close: close_rect,
    } = right_zone_rects(bar_rect);
    if caption_btn(ui, t, close_rect, CaptionKind::Close, focused).clicked() {
        ui.ctx().send_viewport_cmd(ViewportCommand::Close);
    }
    let max_kind = if maximized {
        CaptionKind::Restore
    } else {
        CaptionKind::Maximize
    };
    if caption_btn(ui, t, max_rect, max_kind, focused).clicked() {
        ui.ctx()
            .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
    }
    if caption_btn(ui, t, min_rect, CaptionKind::Minimize, focused).clicked() {
        ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
    }

    if tool_icon_button(
        ui,
        t,
        gear_rect,
        "tb_settings",
        "Settings (Ctrl+,)",
        settings_open,
        focused,
        icons::paint_titlebar_settings_gear,
    )
    .clicked()
    {
        actions.push(TitlebarAction::OpenSettings);
    }

    for (tab, rect) in DockTab::ALL.into_iter().zip(dock_tab_rects) {
        let salt = format!("tb_dock_tab_{}", tab.title());
        if model.entry {
            // Shown disabled so the right zone keeps its fixed width and order.
            let resp = ui.interact(rect, ui.id().with(&salt), Sense::hover());
            dock::paint_tab_icon(
                ui.painter(),
                rect.center(),
                tab,
                t.muted.gamma_multiply(0.35),
            );
            resp.on_hover_text(ENTRY_REVIEW_TOOLTIP);
            continue;
        }
        let open = dock_tab_open(model, tab);
        let tip = format!(
            "{} {} (Ctrl+Alt+B)",
            if open { "Hide" } else { "Show" },
            tab.title()
        );
        let badge = dock_tab_badge(model, tab);
        if tool_icon_button(ui, t, rect, &salt, &tip, open, focused, |p, c, col| {
            dock::paint_tab_icon(p, c, tab, col);
            if badge {
                p.circle_filled(c + Vec2::new(8.5, -7.0), 3.0, t.purple);
            }
        })
        .clicked()
        {
            actions.push(TitlebarAction::ToggleDockTab(tab));
        }
    }
    let right_start_x = gear_rect.left();

    // 4. Centered name, then icon-only sandbox and live-status controls.
    // The status pair is its own group, a group gap before Settings.
    let cn_rect = Rect::from_center_size(
        Pos2::new(right_start_x - GROUP_GAP - TOOL_BTN * 0.5, cy),
        Vec2::splat(TOOL_BTN),
    );
    let sb_rect = Rect::from_center_size(
        Pos2::new(cn_rect.left() - TOOL_PAIR_GAP - TOOL_BTN * 0.5, cy),
        Vec2::splat(TOOL_BTN),
    );

    if layout.show_wordmark {
        // The app icon and the name are centered together as one unit.
        let galley =
            ui.painter()
                .layout_no_wrap("Petard".into(), FontId::proportional(14.0), active_ink);
        let wm_size = galley.size();
        let logo_aspect = {
            let s = logo.size_vec2();
            if s.y > 0.0 {
                s.x / s.y
            } else {
                1.0
            }
        };
        let logo_w = (LOGO_SLOT * logo_aspect).clamp(1.0, LOGO_SLOT);
        let logo_h = (logo_w / logo_aspect.max(0.01)).clamp(1.0, LOGO_SLOT);
        let unit_w = logo_w + LOGO_GAP + wm_size.x;
        let left_limit = left_end_x + 8.0;
        let right_limit = sb_rect.left() - 8.0;
        let mut cx = bar_rect.center().x;
        let half = unit_w * 0.5;
        if cx - half < left_limit {
            cx = left_limit + half;
        }
        if cx + half > right_limit {
            cx = right_limit - half;
        }
        if right_limit - left_limit >= unit_w {
            let unit_left = cx - half;
            let logo_rect = Rect::from_center_size(
                Pos2::new(unit_left + logo_w * 0.5, cy),
                Vec2::new(logo_w, logo_h),
            );
            egui::Image::new(logo)
                .tint(if focused {
                    Color32::WHITE
                } else {
                    Color32::from_white_alpha(180)
                })
                .paint_at(ui, logo_rect);
            let wm_rect = Rect::from_min_size(
                Pos2::new(logo_rect.right() + LOGO_GAP, cy - wm_size.y * 0.5),
                wm_size,
            );
            ui.painter().galley(wm_rect.left_top(), galley, active_ink);
            let galley_b = ui.painter().layout_no_wrap(
                "Petard".into(),
                FontId::proportional(14.0),
                active_ink,
            );
            ui.painter().galley(
                wm_rect.left_top() + Vec2::new(0.4, 0.0),
                galley_b,
                active_ink,
            );
            ui.interact(
                logo_rect.union(wm_rect),
                ui.id().with("tb_wordmark"),
                Sense::hover(),
            )
            .on_hover_text(format!(
                "Petard {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("PETARD_GIT_SHA")
            ));
        }
    }

    // Muted vector icons like every other title-bar button. Their state is a calm
    // attention dot, shown only when something needs a look; the tooltip has the details.
    if layout.show_status_chips && sb_rect.left() > left_end_x + 4.0 {
        let sb_badge = model.sandbox_badge();
        if tool_icon_button(
            ui,
            t,
            sb_rect,
            "tb_sandbox_chip",
            &model.sandbox_tooltip,
            false,
            focused,
            |p, c, col| {
                icons::paint_shield(p, c, col);
                paint_status_badge(p, c, sb_badge);
            },
        )
        .clicked()
        {
            actions.push(TitlebarAction::OpenConnectionSettings);
        }

        let cn_badge = model.connection_badge();
        if tool_icon_button(
            ui,
            t,
            cn_rect,
            "tb_conn_chip",
            &model.connection_tooltip,
            false,
            focused,
            |p, c, col| {
                icons::paint_surface_icon(p, c, col);
                paint_status_badge(p, c, cn_badge);
            },
        )
        .clicked()
        {
            actions.push(TitlebarAction::OpenConnectionSettings);
        }
    }

    actions
}

const COPIED_FLASH_S: f64 = 1.5;
const IDENT_H: f32 = 26.0;
const IDENT_PAD_X: f32 = 7.0;
const IDENT_ICON_W: f32 = 14.0;
const IDENT_ICON_GAP: f32 = 6.0;
const IDENT_MIN_TEXT_W: f32 = 40.0;
/// Project name text kept before the repo indicator may take any room.
const IDENT_NAME_CAP: f32 = 200.0;

fn text_w(ui: &Ui, text: &str, font: &FontId) -> f32 {
    ui.fonts(|f| f.layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE))
        .size()
        .x
}

/// Tail-truncates `text` with ASCII `...` to fit `max_w`.
fn fit_text(ui: &Ui, text: &str, font: &FontId, max_w: f32) -> String {
    if text_w(ui, text, font) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for n in (1..chars.len()).rev() {
        let candidate = format!("{}...", chars[..n].iter().collect::<String>().trim_end());
        if text_w(ui, &candidate, font) <= max_w {
            return candidate;
        }
    }
    "...".into()
}

/// One borderless, hoverable identity segment (icon + label); click copies `copy`.
#[allow(clippy::too_many_arguments)]
fn identity_segment(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: &str,
    left: f32,
    cy: f32,
    label: &str,
    font: FontId,
    strong: bool,
    tooltip: &str,
    copy: Option<&str>,
    focused: bool,
    paint_icon: impl FnOnce(&egui::Painter, Pos2, Color32),
) -> Rect {
    let label_w = text_w(ui, label, &font);
    let w = IDENT_PAD_X * 2.0 + IDENT_ICON_W + IDENT_ICON_GAP + label_w;
    let rect = Rect::from_min_size(Pos2::new(left, cy - IDENT_H * 0.5), Vec2::new(w, IDENT_H));
    let id = ui.id().with(id_salt);
    let resp = ui.interact(rect, id, Sense::click());
    let now = ui.input(|i| i.time);
    let copied_until: Option<f64> = ui.ctx().data(|d| d.get_temp(id.with("copied")));
    let copied = copied_until.is_some_and(|until| now < until);
    if copied {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
    }
    if ui.is_rect_visible(rect) {
        if resp.is_pointer_button_down_on() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), t.caption_pressed);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), t.caption_hover);
        }
        let ink = if resp.hovered() || (strong && focused) {
            t.ink
        } else if focused {
            t.muted
        } else {
            t.muted.gamma_multiply(0.7)
        };
        let icon_c = Pos2::new(rect.left() + IDENT_PAD_X + IDENT_ICON_W * 0.5, cy);
        if copied {
            icons::paint_check_icon(ui.painter(), icon_c, t.ok);
        } else {
            let icon_ink = if resp.hovered() { t.ink } else { t.muted };
            paint_icon(ui.painter(), icon_c, icon_ink);
        }
        ui.painter().text(
            Pos2::new(
                rect.left() + IDENT_PAD_X + IDENT_ICON_W + IDENT_ICON_GAP,
                cy,
            ),
            Align2::LEFT_CENTER,
            label,
            font,
            ink,
        );
    }
    let resp = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    if resp.clicked() {
        if let Some(text) = copy {
            ui.ctx().copy_text(text.to_string());
            ui.ctx()
                .data_mut(|d| d.insert_temp(id.with("copied"), now + COPIED_FLASH_S));
        }
    }
    rect
}

/// Project name, then the current repository + branch. Drops the repo first, then
/// tail-truncates the project name, to stay inside `max_w`. Returns the cluster's right edge.
fn paint_identity_cluster(
    ui: &mut Ui,
    t: &Tokens,
    model: &TitlebarModel,
    left: f32,
    cy: f32,
    max_w: f32,
    focused: bool,
) -> Option<f32> {
    let chrome = IDENT_PAD_X * 2.0 + IDENT_ICON_W + IDENT_ICON_GAP;
    let name_font = FontId::proportional(13.0);
    let repo_font = FontId::proportional(12.0);
    let name = model.project.as_ref().and_then(|p| p.display_name());
    let repo_label = model.repo.as_ref().map(RepoInfo::label);

    let repo_full_w = repo_label
        .as_deref()
        .map(|l| chrome + text_w(ui, l, &repo_font))
        .unwrap_or(0.0);
    let gap = if name.is_some() && repo_label.is_some() {
        2.0
    } else {
        0.0
    };
    // The project name has priority: it keeps up to `IDENT_NAME_CAP` of text, and the repo
    // only appears when it fits next to that.
    let name_keep_w = name
        .map(|n| chrome + text_w(ui, n, &name_font).min(IDENT_NAME_CAP))
        .unwrap_or(0.0);
    let show_repo = repo_label.is_some() && name_keep_w + gap + repo_full_w <= max_w;
    let repo_w = if show_repo { repo_full_w + gap } else { 0.0 };
    let mut x = left;
    let mut right = None;

    if let (Some(name), Some(proj)) = (name, model.project.as_ref()) {
        let text_max = max_w - repo_w - chrome;
        if text_max >= IDENT_MIN_TEXT_W.min(text_w(ui, name, &name_font)) {
            let fitted = fit_text(ui, name, &name_font, text_max);
            let r = identity_segment(
                ui,
                t,
                "tb_project",
                x,
                cy,
                &fitted,
                name_font,
                true,
                &proj.tooltip_text(),
                proj.copy_value(),
                focused,
                icons::paint_folder_icon,
            );
            x = r.right() + gap;
            right = Some(r.right());
        }
    }
    if show_repo {
        if let (Some(repo), Some(label)) = (model.repo.as_ref(), repo_label.as_deref()) {
            let r = identity_segment(
                ui,
                t,
                "tb_repo",
                x,
                cy,
                label,
                repo_font,
                false,
                &repo.tooltip_text(model.source_badge),
                repo.copy_value(),
                focused,
                icons::paint_git_branch,
            );
            right = Some(r.right());
        }
    }
    right
}

/// A title-bar status icon's attention state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusBadge {
    /// Works, but needs a look (guard off, reconnecting).
    Warn,
    /// Not working (unreachable, offline).
    Error,
}

impl StatusBadge {
    /// The shared attention-dot colors, the same as the dock tabs' dots.
    pub fn color(self) -> Color32 {
        match self {
            StatusBadge::Warn => crate::shell::ATTENTION_WARN,
            StatusBadge::Error => crate::shell::ATTENTION_ERROR,
        }
    }
}

/// The attention dot cut out of a status icon's top-right corner, as on dock tabs.
fn paint_status_badge(p: &egui::Painter, c: Pos2, badge: Option<StatusBadge>) {
    if let Some(b) = badge {
        let dc = c + Vec2::new(7.0, -6.5);
        p.circle_filled(dc, 4.0, crate::shell::SHELL_BG);
        p.circle_filled(dc, 2.6, b.color());
    }
}

/// Whether the dock is showing `tab`.
fn dock_tab_open(model: &TitlebarModel, tab: DockTab) -> bool {
    model.review_open && model.dock_active == tab
}

/// The tab's status badge on its title-bar button: Review's unseen-changes pulse.
fn dock_tab_badge(model: &TitlebarModel, tab: DockTab) -> bool {
    match tab {
        DockTab::Review => model.review_unseen_pulse,
        DockTab::Context => model.context_near_limit,
        DockTab::Terminal => model.terminal_waiting,
    }
}

#[allow(clippy::too_many_arguments)]
fn tool_icon_button(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    id_salt: &str,
    tooltip: &str,
    selected: bool,
    focused: bool,
    paint_icon: impl FnOnce(&egui::Painter, Pos2, Color32),
) -> egui::Response {
    let resp = ui.interact(rect, ui.id().with(id_salt), Sense::click());
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();
    if ui.is_rect_visible(rect) {
        if pressed {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), t.caption_pressed);
        } else if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), t.caption_hover);
        }
        let color = if selected {
            t.purple
        } else if hovered {
            t.ink
        } else if focused {
            t.muted
        } else {
            t.muted.gamma_multiply(0.7)
        };
        paint_icon(ui.painter(), rect.center(), color);
    }
    // The icon's name is the tooltip's first line ("Connection: Offline"), so its state
    // reaches assistive tech as text, not only as a coloured dot (#993 M1).
    let name = tooltip.lines().next().unwrap_or(tooltip);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Back / Forward chevron button; greyed out and inert when history has nowhere to go.
fn nav_step_button(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    step: crate::nav_history::NavStep,
    enabled: bool,
    focused: bool,
) -> bool {
    let dir = match step {
        crate::nav_history::NavStep::Back => icons::ChevronDir::Left,
        crate::nav_history::NavStep::Forward => icons::ChevronDir::Right,
    };
    let tip = crate::nav_history::tooltip(step);
    let salt = match step {
        crate::nav_history::NavStep::Back => "tb_nav_back",
        crate::nav_history::NavStep::Forward => "tb_nav_forward",
    };
    if enabled {
        return tool_icon_button(ui, t, rect, salt, tip, false, focused, |p, c, col| {
            icons::paint_chevron(p, c, dir, 11.0, col)
        })
        .clicked();
    }
    let resp = ui.interact(rect, ui.id().with(salt), Sense::hover());
    if ui.is_rect_visible(rect) {
        icons::paint_chevron(
            ui.painter(),
            rect.center(),
            dir,
            11.0,
            t.muted.gamma_multiply(0.35),
        );
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, false, tip));
    resp.on_hover_text(tip);
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptionKind {
    Minimize,
    Maximize,
    Restore,
    Close,
}

fn caption_tooltip(kind: CaptionKind) -> &'static str {
    match kind {
        CaptionKind::Minimize => "Minimize",
        CaptionKind::Maximize => "Maximize",
        CaptionKind::Restore => "Restore Down",
        CaptionKind::Close => "Close",
    }
}

fn caption_btn(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    kind: CaptionKind,
    focused: bool,
) -> egui::Response {
    let id_salt = match kind {
        CaptionKind::Minimize => "cap_min",
        CaptionKind::Maximize | CaptionKind::Restore => "cap_max",
        CaptionKind::Close => "cap_close",
    };
    let resp = ui.interact(rect, ui.id().with(id_salt), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let pressed = resp.is_pointer_button_down_on();
        let fill = match (kind, pressed, hovered) {
            (CaptionKind::Close, true, _) => t.close_pressed,
            (CaptionKind::Close, false, true) => t.close_hover,
            (_, true, _) => t.caption_pressed,
            (_, false, true) => t.caption_hover,
            _ => Color32::TRANSPARENT,
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
        }
        let ink = if kind == CaptionKind::Close && (hovered || pressed) {
            Color32::WHITE
        } else if focused || hovered || pressed {
            t.ink
        } else {
            t.muted.gamma_multiply(0.7)
        };
        let p = ui.painter();
        let ppp = ui.ctx().pixels_per_point();
        let snap = |v: f32| (v * ppp).round() / ppp;
        let cx = snap(rect.center().x);
        let cy = snap(rect.center().y);
        let stroke = Stroke::new(1.0_f32, ink);

        match kind {
            CaptionKind::Minimize => {
                let y = snap(cy + 0.5);
                p.line_segment([Pos2::new(cx - 5.0, y), Pos2::new(cx + 5.0, y)], stroke);
            }
            CaptionKind::Maximize => {
                let r = Rect::from_min_max(
                    Pos2::new(snap(cx - 5.0), snap(cy - 5.0)),
                    Pos2::new(snap(cx + 5.0), snap(cy + 5.0)),
                );
                p.rect_stroke(r, CornerRadius::ZERO, stroke, StrokeKind::Inside);
            }
            CaptionKind::Restore => {
                // Two offset 8 pt squares with front square knocked out to the bar fill.
                let back = Rect::from_min_size(
                    Pos2::new(snap(cx - 3.0), snap(cy - 5.0)),
                    Vec2::splat(8.0),
                );
                let front = Rect::from_min_size(
                    Pos2::new(snap(cx - 5.0), snap(cy - 3.0)),
                    Vec2::splat(8.0),
                );
                let knockout = if fill != Color32::TRANSPARENT {
                    fill
                } else {
                    crate::shell::sample_backdrop_color(rect.center(), ui.ctx().screen_rect())
                };
                p.rect_stroke(back, CornerRadius::ZERO, stroke, StrokeKind::Inside);
                p.rect_filled(front, CornerRadius::ZERO, knockout);
                p.rect_stroke(front, CornerRadius::ZERO, stroke, StrokeKind::Inside);
            }
            CaptionKind::Close => {
                let s = 4.8;
                p.line_segment(
                    [Pos2::new(cx - s, cy - s), Pos2::new(cx + s, cy + s)],
                    stroke,
                );
                p.line_segment(
                    [Pos2::new(cx + s, cy - s), Pos2::new(cx - s, cy + s)],
                    stroke,
                );
            }
        }
    }
    resp.on_hover_text(caption_tooltip(kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HostProject, HostRunInfo, HostStatus};
    use eframe::egui::{Event, Modifiers, PointerButton, RawInput, ViewportId};

    fn sample_status(
        guard: Option<&str>,
        health_guard: Option<&str>,
        project_name: &str,
    ) -> StatusSnapshot {
        StatusSnapshot {
            source: "surface :7410".into(),
            host: Some(HostStatus {
                status: "idle".into(),
                session_id: "host-1".into(),
                ok: true,
                provider: "xai".into(),
                model: "grok-4.7".into(),
                fast_model: "grok-4-fast-non-reasoning".into(),
                reasoning_effort: "high".into(),
                provider_ready: true,
                control: "127.0.0.1:7400".into(),
                last_error: None,
                project: Some(HostProject {
                    id: "proj-1".into(),
                    name: project_name.into(),
                    kind: "chat".into(),
                    toolchain: "c-gnu".into(),
                    workspace_path: "/workspace/projects/proj-1".into(),
                    mount_status: "ready".into(),
                    ..Default::default()
                }),
                run: Some(HostRunInfo {
                    guard: guard.map(str::to_string),
                    live_targets: 1,
                }),
                ..Default::default()
            }),
            error: None,
            health_host_guard: health_guard.map(str::to_string),
            surface_latency_ms: Some(4),
            ..Default::default()
        }
    }

    fn ir_with_backend(backend: &str) -> IrFeedState {
        let mut ir = IrFeedState::default();
        if !backend.is_empty() {
            ir.graph = Some(
                serde_json::from_value(serde_json::json!({
                    "version": 1,
                    "sandbox_backend": backend
                }))
                .expect("valid IrGraphDto"),
            );
        }
        ir
    }

    fn dummy_logo(ctx: &egui::Context) -> TextureHandle {
        ctx.load_texture(
            "test_logo",
            egui::ColorImage::new([18, 18], Color32::WHITE),
            egui::TextureOptions::LINEAR,
        )
    }

    #[test]
    fn tier_boundaries_and_min_drag_gap_with_60_char_project() {
        assert_eq!(tier(760.0), Tier::Narrow);
        assert_eq!(tier(899.0), Tier::Narrow);
        assert_eq!(tier(900.0), Tier::Compact);
        assert_eq!(tier(1279.0), Tier::Compact);
        assert_eq!(tier(1280.0), Tier::Full);

        let long_name = "a".repeat(60);
        let snap = sample_status(Some("on"), Some("on"), &long_name);
        let ir = ir_with_backend("docker");
        let bus = BusState {
            connected: true,
            ..Default::default()
        };
        let model = TitlebarModel::from_state(&snap, &ir, &bus, ReviewMode::Docked, false, false);

        // 760 px windows at 1.25x and 1.5x UI zoom leave 608 and about 507 pt (#984).
        for w in [
            760.0_f32,
            899.0,
            900.0,
            1279.0,
            1280.0,
            760.0 / 1.25,
            760.0 / 1.5,
        ] {
            for m in [&model, &model.clone().on_entry()] {
                let l = compute_layout(m, w);
                assert!(
                    l.drag_gap >= MIN_DRAG_GAP - 0.5,
                    "width {w} violated MIN_DRAG_GAP: got {}",
                    l.drag_gap
                );
                if l.show_wordmark {
                    // The name (kept centered where it can be) fits between the left cluster
                    // plus the identity cluster and the status pair before the right zone.
                    let chips_w = TOOL_BTN + TOOL_PAIR_GAP + TOOL_BTN + GROUP_GAP;
                    let (lo, hi) = (l.left_w + l.project_max_w, w - l.right_w - chips_w);
                    assert!(
                        hi - lo >= l.center_w,
                        "width {w}: the {} pt wordmark does not fit in {lo}..{hi}",
                        l.center_w
                    );
                }
            }
        }
    }

    #[test]
    fn titlebar_model_states_and_never_emits_constant_isolated() {
        let bus = BusState {
            connected: true,
            ..Default::default()
        };

        // Offline.
        let offline = StatusSnapshot {
            source: String::new(),
            host: None,
            error: Some("unreachable".into()),
            health_host_guard: None,
            surface_latency_ms: None,
            ..Default::default()
        };
        let m_off = TitlebarModel::from_state(
            &offline,
            &IrFeedState::default(),
            &BusState::default(),
            ReviewMode::Docked,
            false,
            false,
        );
        assert_eq!(m_off.sandbox_badge(), Some(StatusBadge::Error));
        assert_eq!(m_off.connection_badge(), Some(StatusBadge::Error));
        assert_eq!(m_off.connection_state, ConnectionState::Offline);
        assert!(m_off
            .connection_tooltip
            .starts_with("Connection: Offline\n"));
        assert_eq!(m_off.connection_label_full, "Offline");
        assert!(!m_off.sandbox_label_full.contains("ISOLATED"));

        // Guard off -> yellow attention dot.
        let s_off = sample_status(Some("off"), Some("off"), "demo");
        let m_guard_off = TitlebarModel::from_state(
            &s_off,
            &ir_with_backend("docker"),
            &bus,
            ReviewMode::Docked,
            false,
            false,
        );
        assert_eq!(m_guard_off.sandbox_state, SandboxState::GuardOff);
        assert_eq!(m_guard_off.sandbox_badge(), Some(StatusBadge::Warn));
        assert_eq!(m_guard_off.sandbox_label_full, "docker - guard off");
        assert!(m_guard_off
            .sandbox_tooltip
            .starts_with("Sandbox: docker - guard off\n"));

        // Guard on + docker, live -> no attention dots, "docker - guard on".
        let s_on = sample_status(Some("on"), Some("on"), "demo");
        let m_on = TitlebarModel::from_state(
            &s_on,
            &ir_with_backend("docker"),
            &bus,
            ReviewMode::Docked,
            false,
            false,
        );
        assert_eq!(m_on.sandbox_state, SandboxState::GuardOn);
        assert_eq!(m_on.sandbox_badge(), None);
        assert_eq!(m_on.connection_badge(), None);
        assert_eq!(m_on.sandbox_label_full, "docker - guard on");
        assert!(!m_on.guard_mismatch);
        assert_eq!(m_on.connection_label_full, "Live");
        assert!(!m_on.connection_label_full.contains("grok"));
        assert!(!m_on.connection_label_compact.contains("grok"));

        // Backend unknown -> "sandbox - guard on", still no dot.
        let m_unk = TitlebarModel::from_state(
            &s_on,
            &IrFeedState::default(),
            &bus,
            ReviewMode::Docked,
            false,
            false,
        );
        assert_eq!(m_unk.sandbox_badge(), None);
        assert_eq!(m_unk.sandbox_label_full, "sandbox - guard on");

        // /health vs run.guard mismatch flagged.
        let s_mis = sample_status(Some("off"), Some("on"), "demo");
        let m_mis = TitlebarModel::from_state(
            &s_mis,
            &ir_with_backend("docker"),
            &bus,
            ReviewMode::Docked,
            false,
            false,
        );
        assert!(m_mis.guard_mismatch);
        assert!(m_mis.sandbox_tooltip.contains("Warning:"));
        assert_eq!(m_mis.sandbox_badge(), Some(StatusBadge::Warn));
        assert!(m_mis.sandbox_tooltip.starts_with(
            "Sandbox: docker - guard mismatch
"
        ));
    }

    #[test]
    fn titlebar_and_entry_share_readiness() {
        use crate::readiness::{classify, ReadinessState};
        let bus = BusState::default();
        let ir = ir_with_backend("docker");
        let offline = StatusSnapshot {
            error: Some("connection refused".into()),
            host: None,
            ..sample_status(Some("on"), Some("on"), "demo")
        };
        let cases = [
            (offline, SandboxState::Unreachable, ReadinessState::Offline),
            (
                sample_status(Some("off"), Some("off"), "demo"),
                SandboxState::GuardOff,
                ReadinessState::Degraded,
            ),
            (
                sample_status(Some("off"), Some("on"), "demo"),
                SandboxState::GuardOn,
                ReadinessState::Degraded,
            ),
            (
                sample_status(Some("on"), Some("on"), "demo"),
                SandboxState::GuardOn,
                ReadinessState::Ready,
            ),
        ];
        for (snap, chip, pill) in cases {
            let m = TitlebarModel::from_state(&snap, &ir, &bus, ReviewMode::Docked, false, false);
            let r = classify(&snap, &ir);
            assert_eq!((m.sandbox_state, r.state), (chip, pill));
            if pill != ReadinessState::Offline {
                assert!(r.full.contains("docker") || pill == ReadinessState::Degraded);
                assert_eq!(m.guard_mismatch, r.full.ends_with("guard mismatch"));
            }
        }
    }

    fn run_titlebar_frame(
        ctx: &egui::Context,
        logo: &TextureHandle,
        model: &TitlebarModel,
        events: Vec<Event>,
        maximized: bool,
        time: f64,
    ) -> (Vec<TitlebarAction>, Vec<ViewportCommand>) {
        run_titlebar_frame_w(ctx, logo, model, events, maximized, time, 1280.0)
    }

    fn run_titlebar_frame_w(
        ctx: &egui::Context,
        logo: &TextureHandle,
        model: &TitlebarModel,
        events: Vec<Event>,
        maximized: bool,
        time: f64,
        width: f32,
    ) -> (Vec<TitlebarAction>, Vec<ViewportCommand>) {
        let t = Tokens::default();
        let vp = egui::ViewportInfo {
            maximized: Some(maximized),
            ..Default::default()
        };
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(ViewportId::ROOT, vp);
        let raw = RawInput {
            time: Some(time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 800.0))),
            viewports,
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let out = ctx.run(raw, |ctx| {
            egui::TopBottomPanel::top("tb_test")
                .exact_height(TITLEBAR_H)
                .frame(egui::Frame::NONE.fill(t.bg_deep))
                .show(ctx, |ui| {
                    actions = show(ui, &t, model, logo, false);
                });
        });
        let cmds = out
            .viewport_output
            .get(&ViewportId::ROOT)
            .map(|o| o.commands.clone())
            .unwrap_or_default();
        (actions, cmds)
    }

    #[test]
    fn drag_on_empty_bar_starts_drag_but_buttons_win_clicks_without_drag() {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let bus = BusState {
            connected: true,
            ..Default::default()
        };
        let model = TitlebarModel::from_state(
            &sample_status(Some("on"), Some("on"), "demo"),
            &ir_with_backend("docker"),
            &bus,
            ReviewMode::Docked,
            false,
            false,
        );

        // Warmup frame.
        let _ = run_titlebar_frame(&ctx, &logo, &model, vec![], false, 0.0);

        // Press + drag on empty bar space (x = 420, y = 20) -> StartDrag.
        let p0 = Pos2::new(420.0, 20.0);
        let p1 = Pos2::new(436.0, 20.0);
        let _ = run_titlebar_frame(
            &ctx,
            &logo,
            &model,
            vec![
                Event::PointerMoved(p0),
                Event::PointerButton {
                    pos: p0,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            false,
            0.1,
        );
        let (_, cmds) = run_titlebar_frame(
            &ctx,
            &logo,
            &model,
            vec![Event::PointerMoved(p1)],
            false,
            0.15,
        );
        let _ = run_titlebar_frame(
            &ctx,
            &logo,
            &model,
            vec![Event::PointerButton {
                pos: p1,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            false,
            0.2,
        );
        assert!(
            cmds.contains(&ViewportCommand::StartDrag),
            "empty bar drag must emit StartDrag, got {cmds:?}"
        );

        // Click on the Settings gear, left of the dock tab buttons.
        let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, TITLEBAR_H));
        let gear_pos = Pos2::new(right_zone_rects(bar).settings.center().x, 20.0);
        let (_, cmds_press) = run_titlebar_frame(
            &ctx,
            &logo,
            &model,
            vec![
                Event::PointerMoved(gear_pos),
                Event::PointerButton {
                    pos: gear_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            false,
            1.0,
        );
        let (acts_rel, cmds_rel) = run_titlebar_frame(
            &ctx,
            &logo,
            &model,
            vec![
                Event::PointerMoved(gear_pos + Vec2::new(1.0, 0.0)),
                Event::PointerButton {
                    pos: gear_pos + Vec2::new(1.0, 0.0),
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            false,
            1.05,
        );
        assert!(!cmds_press.contains(&ViewportCommand::StartDrag));
        assert!(!cmds_rel.contains(&ViewportCommand::StartDrag));
        assert_eq!(acts_rel, vec![TitlebarAction::OpenSettings]);
    }

    #[test]
    fn right_zone_orders_settings_then_panel_right_then_captions_in_every_tier() {
        let model = TitlebarModel::from_state(
            &sample_status(Some("on"), Some("on"), &"p".repeat(60)),
            &ir_with_backend("docker"),
            &BusState::default(),
            ReviewMode::Docked,
            false,
            true,
        );
        for (w, want) in [
            (760.0, Tier::Narrow),
            (1000.0, Tier::Compact),
            (1440.0, Tier::Full),
        ] {
            let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, TITLEBAR_H));
            let z = right_zone_rects(bar);
            let last = z.dock_tabs[DOCK_TAB_BUTTONS - 1];
            let order = [
                z.settings,
                z.dock_tabs[0],
                last,
                z.minimize,
                z.maximize,
                z.close,
            ];
            for pair in order.windows(2) {
                assert!(
                    pair[0].right() <= pair[1].left() + 0.01,
                    "width {w}: right zone must read [Settings][panel-right][min][max][close]"
                );
            }
            assert!((last.right() + ITEM_GAP - z.minimize.left()).abs() < 0.01);
            // Settings and the dock tabs are separate groups; the tabs sit close together.
            assert!((z.settings.right() + GROUP_GAP - z.dock_tabs[0].left()).abs() < 0.01);
            for pair in z.dock_tabs.windows(2) {
                assert!((pair[0].right() + TOOL_PAIR_GAP - pair[1].left()).abs() < 0.01);
            }
            assert!((z.close.right() - w).abs() < 0.01);
            assert!((w - z.settings.left() - RIGHT_ZONE_W).abs() < 0.01);

            let l = compute_layout(&model, w);
            assert_eq!(l.tier, want);
            assert_eq!(l.right_w, RIGHT_ZONE_W);
            assert!(
                l.drag_gap >= MIN_DRAG_GAP - 0.5,
                "width {w}: drag gap {}",
                l.drag_gap
            );
        }
    }

    #[test]
    fn settings_and_panel_right_clicks_hit_swapped_positions_in_every_tier() {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let model = TitlebarModel::from_state(
            &sample_status(Some("on"), Some("on"), "demo"),
            &ir_with_backend("docker"),
            &BusState::default(),
            ReviewMode::Docked,
            false,
            false,
        );
        let mut time = 0.0;
        for w in [760.0_f32, 1000.0, 1440.0] {
            let z = right_zone_rects(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, TITLEBAR_H)));
            for (pos, want) in [
                (z.settings.center(), TitlebarAction::OpenSettings),
                (
                    z.dock_tabs[0].center(),
                    TitlebarAction::ToggleDockTab(DockTab::Review),
                ),
            ] {
                let _ = run_titlebar_frame_w(&ctx, &logo, &model, vec![], false, time, w);
                let press = vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ];
                let _ = run_titlebar_frame_w(&ctx, &logo, &model, press, false, time + 0.05, w);
                let release = vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }];
                let (acts, _) =
                    run_titlebar_frame_w(&ctx, &logo, &model, release, false, time + 0.1, w);
                assert_eq!(acts, vec![want], "width {w} at {pos:?}");
                time += 1.0;
            }
        }
    }

    #[test]
    fn double_click_empty_bar_toggles_maximized_but_gear_does_not() {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let model = TitlebarModel::from_state(
            &sample_status(Some("on"), Some("on"), "demo"),
            &ir_with_backend("docker"),
            &BusState::default(),
            ReviewMode::Docked,
            false,
            false,
        );
        let _ = run_titlebar_frame(&ctx, &logo, &model, vec![], false, 0.0);

        let click_at = |ctx: &egui::Context, pos: Pos2, maximized: bool, t0: f64| {
            let _ = run_titlebar_frame(
                ctx,
                &logo,
                &model,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ],
                maximized,
                t0,
            );
            run_titlebar_frame(
                ctx,
                &logo,
                &model,
                vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                maximized,
                t0 + 0.05,
            )
        };

        let empty = Pos2::new(420.0, 20.0);
        let _ = click_at(&ctx, empty, false, 1.0);
        let (_, cmds1) = click_at(&ctx, empty, false, 1.15);
        assert!(
            cmds1.contains(&ViewportCommand::Maximized(true)),
            "double-click empty bar must maximize, got {cmds1:?}"
        );

        // Wait past double-click window, then double-click maximized bar to restore.
        let _ = click_at(&ctx, empty, true, 3.0);
        let (_, cmds2) = click_at(&ctx, empty, true, 3.15);
        assert!(
            cmds2.contains(&ViewportCommand::Maximized(false)),
            "double-click maximized bar must restore, got {cmds2:?}"
        );

        // Double-click on gear must not maximize.
        let gear = Pos2::new(1088.0, 20.0);
        let _ = click_at(&ctx, gear, false, 5.0);
        let (_, cmds_gear) = click_at(&ctx, gear, false, 5.15);
        assert!(
            !cmds_gear
                .iter()
                .any(|c| matches!(c, ViewportCommand::Maximized(_))),
            "double-click on gear must not emit Maximized, got {cmds_gear:?}"
        );
    }

    fn demo_model() -> TitlebarModel {
        TitlebarModel::from_state(
            &sample_status(Some("on"), Some("on"), "demo"),
            &ir_with_backend("docker"),
            &BusState::default(),
            ReviewMode::Docked,
            false,
            false,
        )
    }

    /// Press at `pos`, optionally move to `to`, then release; returns the merged output.
    fn gesture(
        ctx: &egui::Context,
        logo: &TextureHandle,
        model: &TitlebarModel,
        pos: Pos2,
        to: Option<Pos2>,
        time: f64,
    ) -> (Vec<TitlebarAction>, Vec<ViewportCommand>) {
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let mut acts = Vec::new();
        let mut cmds = Vec::new();
        let mut frames = vec![vec![Event::PointerMoved(pos), button(pos, true)]];
        if let Some(to) = to {
            frames.push(vec![Event::PointerMoved(to)]);
        }
        frames.push(vec![button(to.unwrap_or(pos), false)]);
        for (k, events) in frames.into_iter().enumerate() {
            let (a, c) =
                run_titlebar_frame(ctx, logo, model, events, false, time + 0.05 * k as f64);
            acts.extend(a);
            cmds.extend(c);
        }
        (acts, cmds)
    }

    #[test]
    fn t1_menu_is_first_on_the_left_and_wins_click_without_drag() {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let model = demo_model();
        let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, TITLEBAR_H));
        let trigger = menu_trigger_rect(bar);
        assert_eq!(trigger.size(), Vec2::splat(TOOL_BTN));
        assert!((trigger.left() - MENU_PAD).abs() < 0.01);
        let _ = run_titlebar_frame(&ctx, &logo, &model, vec![], false, 0.0);

        let (acts, cmds) = gesture(&ctx, &logo, &model, trigger.center(), None, 1.0);
        assert_eq!(acts, vec![TitlebarAction::ToggleAppMenu]);
        assert!(!cmds.contains(&ViewportCommand::StartDrag));

        let start = trigger.center();
        let (acts, cmds) = gesture(
            &ctx,
            &logo,
            &model,
            start,
            Some(start + Vec2::new(40.0, 0.0)),
            2.0,
        );
        assert!(
            !cmds.contains(&ViewportCommand::StartDrag),
            "a drag from the trigger never moves the window"
        );
        assert!(!acts.contains(&TitlebarAction::ToggleSidebar));

        let empty = Pos2::new(420.0, 20.0);
        let (_, cmds) = gesture(
            &ctx,
            &logo,
            &model,
            empty,
            Some(empty + Vec2::new(16.0, 0.0)),
            3.0,
        );
        assert!(cmds.contains(&ViewportCommand::StartDrag));
    }

    #[test]
    fn t2_drag_and_double_click_suppressed_while_menu_open() {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let mut model = demo_model();
        model.menu_open = true;
        let _ = run_titlebar_frame(&ctx, &logo, &model, vec![], false, 0.0);
        ctx.memory_mut(|m| m.open_popup(crate::menu::popup_id()));

        let empty = Pos2::new(420.0, 20.0);
        let (_, drag) = gesture(
            &ctx,
            &logo,
            &model,
            empty,
            Some(empty + Vec2::new(16.0, 0.0)),
            1.0,
        );
        assert!(!drag.contains(&ViewportCommand::StartDrag));
        let (_, c1) = gesture(&ctx, &logo, &model, empty, None, 3.0);
        let (_, c2) = gesture(&ctx, &logo, &model, empty, None, 3.2);
        assert!(
            !c1.iter()
                .chain(c2.iter())
                .any(|c| matches!(c, ViewportCommand::Maximized(_))),
            "double-click maximize is off while the menu is open"
        );

        let trigger = menu_trigger_rect(Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(1280.0, TITLEBAR_H),
        ));
        let (acts, _) = gesture(&ctx, &logo, &model, trigger.center(), None, 5.0);
        assert_eq!(
            acts,
            vec![TitlebarAction::ToggleAppMenu],
            "the trigger still closes the menu"
        );
    }

    #[test]
    fn t3_min_drag_gap_holds_with_menu_trigger_at_760_900_1280() {
        let long = "a".repeat(60);
        let mut snap = sample_status(Some("on"), Some("on"), &long);
        if let Some(p) = snap.host.as_mut().and_then(|h| h.project.as_mut()) {
            p.kind = "github".into();
        }
        let workspace = TitlebarModel::from_state(
            &snap,
            &ir_with_backend("docker"),
            &BusState {
                connected: true,
                ..Default::default()
            },
            ReviewMode::Docked,
            false,
            false,
        );
        assert_eq!(workspace.source_badge, Some(SourceBadge::Github));
        let entry = workspace.clone().on_entry();
        for model in [&workspace, &entry] {
            for w in [760.0_f32, 900.0, 1280.0] {
                let l = compute_layout(model, w);
                assert!(
                    l.drag_gap >= MIN_DRAG_GAP - 0.5,
                    "entry={} width {w}: drag gap {}",
                    model.entry,
                    l.drag_gap
                );
                assert!(l.left_w >= MENU_PAD + TOOL_BTN);
                // The app icon is budgeted with the centered name, not the left cluster.
                assert!(l.center_w >= LOGO_SLOT + LOGO_GAP);
            }
        }
        let wl = compute_layout(&workspace, 1280.0);
        let el = compute_layout(&entry, 1280.0);
        assert!(
            el.left_w < wl.left_w,
            "Entry gives panel-left back to the drag gap"
        );
    }

    #[test]
    fn t4_right_zone_order_unchanged_on_entry_and_workspace() {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let workspace = demo_model();
        let entry = demo_model().on_entry();
        for model in [&workspace, &entry] {
            for w in [760.0_f32, 1000.0, 1440.0] {
                assert_eq!(compute_layout(model, w).right_w, RIGHT_ZONE_W);
            }
        }
        let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, TITLEBAR_H));
        let z = right_zone_rects(bar);
        let _ = run_titlebar_frame(&ctx, &logo, &entry, vec![], false, 0.0);
        let (acts, _) = gesture(&ctx, &logo, &entry, z.settings.center(), None, 1.0);
        assert_eq!(
            acts,
            vec![TitlebarAction::OpenSettings],
            "Settings works on Entry"
        );
        let (acts, _) = gesture(&ctx, &logo, &entry, z.dock_tabs[0].center(), None, 2.0);
        assert!(acts.is_empty(), "panel-right is disabled on Entry");
        let _ = run_titlebar_frame(&ctx, &logo, &workspace, vec![], false, 2.8);
        let (acts, _) = gesture(&ctx, &logo, &workspace, z.dock_tabs[0].center(), None, 3.0);
        assert_eq!(acts, vec![TitlebarAction::ToggleDockTab(DockTab::Review)]);
    }

    #[test]
    fn t4_panel_right_disabled_on_entry_has_tooltip() {
        assert_eq!(ENTRY_REVIEW_TOOLTIP, "Open a project to use the side panel");
        let entry = demo_model().on_entry();
        assert!(!entry.review_open && !entry.review_unseen_pulse);
        assert_eq!((EXIT_MENU_LABEL, EXIT_MENU_SHORTCUT), ("Exit", "Alt+F4"));
    }

    #[test]
    fn t9_titlebar_breadcrumb_shows_start_on_entry_and_name_plus_badge_in_workspace() {
        let ws = demo_model();
        assert!(ws.has_project && !ws.entry);
        assert_eq!(ws.project_name, "demo");
        assert_eq!(
            ws.source_badge, None,
            "sandbox chat projects carry no badge"
        );

        let entry = ws.clone().on_entry();
        assert_eq!(entry.project_name, ENTRY_CRUMB);
        assert!(!entry.has_project && entry.project_meta.is_none());
        assert_eq!(entry.project_tooltip, "No project open");

        for (kind, want) in [
            ("upload", Some("LOCAL")),
            ("local", Some("LOCAL")),
            ("clone", Some("GIT")),
            ("ssh", Some("SSH")),
            ("github", Some("GITHUB")),
            ("chat", None),
        ] {
            assert_eq!(
                SourceBadge::from_kind(kind).map(SourceBadge::label),
                want,
                "{kind}"
            );
        }

        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let _ = run_titlebar_frame(&ctx, &logo, &entry, vec![], false, 0.0);
        // Entry has no sidebar toggle anywhere after the menu.
        let mut hit_sidebar = false;
        for x in (90..200).step_by(6) {
            let (acts, _) = gesture(
                &ctx,
                &logo,
                &entry,
                Pos2::new(x as f32, 20.0),
                None,
                1.0 + x as f64,
            );
            hit_sidebar |= acts.contains(&TitlebarAction::ToggleSidebar);
        }
        assert!(!hit_sidebar, "no sidebar toggle on Entry");
    }

    #[test]
    fn back_and_forward_follow_the_sidebar_toggle_and_only_fire_when_enabled() {
        let snap = sample_status(Some("on"), Some("on"), "demo");
        let ir = ir_with_backend("docker");
        let bus = BusState::default();
        let mut model =
            TitlebarModel::from_state(&snap, &ir, &bus, ReviewMode::Docked, false, false);
        model.nav_can_back = true;
        model.nav_can_forward = false;
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let _ = run_titlebar_frame(&ctx, &logo, &model, vec![], false, 0.0);
        let mut back_x = None;
        let mut forward_hit = false;
        for x in (60..260).step_by(3) {
            let (acts, _) = gesture(
                &ctx,
                &logo,
                &model,
                Pos2::new(x as f32, 20.0),
                None,
                1.0 + x as f64,
            );
            if acts.contains(&TitlebarAction::NavBack) && back_x.is_none() {
                back_x = Some(x);
            }
            forward_hit |= acts.contains(&TitlebarAction::NavForward);
        }
        assert!(back_x.is_some(), "Back fires while history has a page");
        assert!(!forward_hit, "Forward is inert with no forward history");

        model.nav_can_forward = true;
        let mut forward_x = None;
        for x in (60..260).step_by(3) {
            let (acts, _) = gesture(
                &ctx,
                &logo,
                &model,
                Pos2::new(x as f32, 20.0),
                None,
                500.0 + x as f64,
            );
            if acts.contains(&TitlebarAction::NavForward) {
                forward_x = Some(x);
                break;
            }
        }
        assert!(
            forward_x.unwrap() > back_x.unwrap(),
            "Forward sits right of Back"
        );
    }

    #[test]
    fn restore_caption_tooltip_and_review_pulse_dot_gate() {
        assert_eq!(caption_tooltip(CaptionKind::Maximize), "Maximize");
        assert_eq!(caption_tooltip(CaptionKind::Restore), "Restore Down");

        let snap = sample_status(Some("on"), Some("on"), "demo");
        let ir = ir_with_backend("docker");
        let bus = BusState::default();

        let collapsed_with_pulse =
            TitlebarModel::from_state(&snap, &ir, &bus, ReviewMode::Collapsed, true, false);
        assert!(!collapsed_with_pulse.review_open);
        assert!(collapsed_with_pulse.review_unseen_pulse);

        let docked_with_pulse =
            TitlebarModel::from_state(&snap, &ir, &bus, ReviewMode::Docked, true, false);
        assert!(docked_with_pulse.review_open);
        assert!(!docked_with_pulse.review_unseen_pulse);
    }

    fn painted_texts(model: &TitlebarModel, width: f32) -> Vec<String> {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let t = Tokens::default();
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 800.0))),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            egui::TopBottomPanel::top("tb_test")
                .exact_height(TITLEBAR_H)
                .show(ctx, |ui| {
                    let _ = show(ui, &t, model, &logo, false);
                });
        });
        out.shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect()
    }

    fn github_model(name: &str) -> TitlebarModel {
        let mut snap = sample_status(Some("on"), Some("on"), name);
        if let Some(p) = snap.host.as_mut().and_then(|h| h.project.as_mut()) {
            p.kind = "github".into();
            p.source = Some("https://github.com/guzino/petard.git".into());
            p.git_branch = Some("main".into());
        }
        if let Some(h) = snap.host.as_mut() {
            h.fetch_origin = Some("https://github.com/guzino/petard.git".into());
        }
        TitlebarModel::from_state(
            &snap,
            &ir_with_backend("docker"),
            &BusState::default(),
            ReviewMode::Docked,
            false,
            false,
        )
    }

    #[test]
    fn repo_slug_parses_common_remote_forms() {
        for (src, want) in [
            ("https://github.com/guzino/petard", Some("guzino/petard")),
            (
                "https://github.com/guzino/petard.git",
                Some("guzino/petard"),
            ),
            ("git@github.com:guzino/petard.git", Some("guzino/petard")),
            ("ssh://git@gitlab.example.com/team/fw.git", Some("team/fw")),
            ("petard.zip", Some("petard.zip")),
            ("/home/me/src/petard", Some("petard")),
            ("", None),
        ] {
            assert_eq!(repo_slug(src).as_deref(), want, "{src}");
        }
        let repo = RepoInfo::from_host(Some("https://github.com/guzino/petard"), Some("main"))
            .expect("repo");
        assert_eq!(repo.label(), "guzino/petard \u{00B7} main");
        let tip = repo.tooltip_text(Some(SourceBadge::Github));
        assert!(
            tip.contains("Branch: main") && tip.contains("Source: GitHub"),
            "{tip}"
        );
        assert_eq!(repo.copy_value(), Some("https://github.com/guzino/petard"));
        assert!(RepoInfo::from_host(None, Some("  ")).is_none());
        assert_eq!(
            RepoInfo::from_host(None, Some("dev")).map(|r| r.label()),
            Some("dev".to_string())
        );
    }

    #[test]
    fn project_info_tooltip_and_copy_value() {
        let proj = ProjectInfo {
            name: "petard".into(),
            id: "proj-99".into(),
            workspace_path: Some("/workspace/petard".into()),
            origin: Some("git".into()),
        };
        let tip = proj.tooltip_text();
        assert!(tip.contains("Project ID: proj-99"), "tip={tip}");
        assert!(tip.contains("Path: /workspace/petard"), "tip={tip}");
        assert!(tip.contains("Source: Git"), "tip={tip}");
        assert!(tip.contains("Click to copy workspace path"), "tip={tip}");
        assert_eq!(proj.copy_value(), Some("/workspace/petard"));
        let bare = ProjectInfo {
            name: "petard".into(),
            id: "petard".into(),
            workspace_path: None,
            origin: Some("local".into()),
        };
        assert!(!bare.tooltip_text().contains("Project ID:"));
        assert!(bare.tooltip_text().contains("Click to copy project name"));
    }

    /// #1031 review: the repository named in the title bar is petard-host's recorded
    /// origin; the project's agent-writable `source` alone names none.
    #[test]
    fn the_repo_is_the_recorded_origin_not_the_projects_source() {
        let mut snap = sample_status(Some("on"), Some("on"), "petard");
        if let Some(p) = snap.host.as_mut().and_then(|h| h.project.as_mut()) {
            p.kind = "github".into();
            p.source = Some("https://github.com/agent/fork.git".into());
            p.git_branch = Some("main".into());
        }
        let model = |snap: &StatusSnapshot| {
            TitlebarModel::from_state(
                snap,
                &ir_with_backend("docker"),
                &BusState::default(),
                ReviewMode::Docked,
                false,
                false,
            )
        };
        let repo = model(&snap).repo.expect("the branch still shows");
        assert_eq!(repo.slug, None, "{repo:?}");
        assert_eq!(repo.source, None, "{repo:?}");
        snap.host.as_mut().unwrap().fetch_origin = Some("https://github.com/o/r".into());
        let repo = model(&snap).repo.unwrap();
        assert_eq!(repo.slug.as_deref(), Some("o/r"));
    }

    #[test]
    fn titlebar_paints_project_and_repo_on_the_left_and_nothing_on_entry() {
        let ws = github_model("petard");
        let texts = painted_texts(&ws, 1280.0);
        assert!(texts.iter().any(|s| s == "petard"), "{texts:?}");
        assert!(
            texts.iter().any(|s| s == "guzino/petard \u{00B7} main"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|s| s == "Petard"),
            "wordmark stays: {texts:?}"
        );

        let entry = ws.clone().on_entry();
        let entry_texts = painted_texts(&entry, 1280.0);
        assert!(
            !entry_texts
                .iter()
                .any(|s| s == "petard" || s.contains("guzino")),
            "{entry_texts:?}"
        );
        assert_eq!(compute_layout(&entry, 1280.0).project_max_w, 0.0);
    }

    #[test]
    fn narrow_titlebar_drops_repo_before_project_and_keeps_drag_gap() {
        let ws = github_model(&"a".repeat(60));
        for w in [760.0_f32, 900.0, 1280.0, 1920.0] {
            let l = compute_layout(&ws, w);
            assert!(l.drag_gap >= MIN_DRAG_GAP - 0.5, "{w}: {}", l.drag_gap);
            assert!(l.project_max_w <= PROJECT_CLUSTER_MAX_W);
        }
        let narrow = painted_texts(&ws, 760.0);
        assert!(
            !narrow.iter().any(|s| s.contains("guzino")),
            "repo hides first when tight: {narrow:?}"
        );
        assert!(
            narrow
                .iter()
                .any(|s| s.starts_with('a') && s.ends_with("...")),
            "long project name tail-truncates: {narrow:?}"
        );
    }
}
