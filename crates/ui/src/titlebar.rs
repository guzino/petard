// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Custom 40 pt flat dark-neon titlebar for Petard.
//!
//! Layout (left / center / right):
//! - Left: app menu trigger, logo (18 pt), `Petard` wordmark, `panel-left` sidebar toggle
//!   (Workspace only), project identity (`Start` on Entry).
//! - Center: flat sandbox/guard chip and connection chip, both backed by real host/IR/health data.
//! - Right: Settings gear, `panel-right` Review toggle (with unseen-proposed purple dot), and
//!   flush 46 x 40 Windows caption buttons.

use crate::brand;
use crate::bus::BusState;
use crate::icons;
use crate::ir_graph::IrFeedState;
use crate::review::ReviewMode;
use crate::theme::{Tokens, CAPTION_BTN_W, ITEM_GAP, MIN_DRAG_GAP, TITLEBAR_H, TOOL_BTN, ZONE_GAP};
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
    ToggleReview,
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

    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "LOCAL",
            Self::Git => "GIT",
            Self::Ssh => "SSH",
            Self::Github => "GITHUB",
        }
    }

    fn color(self, t: &Tokens) -> Color32 {
        match self {
            Self::Local => t.muted,
            Self::Git => t.cyan,
            Self::Ssh => t.amber,
            Self::Github => t.purple,
        }
    }
}

/// Entry breadcrumb text.
pub const ENTRY_CRUMB: &str = "Start";
pub const ENTRY_REVIEW_TOOLTIP: &str = "Open a project to use the Review pane";

#[derive(Debug, Clone)]
pub struct TitlebarModel {
    pub project_name: String,
    pub project_meta: Option<String>,
    pub project_tooltip: String,
    pub has_project: bool,
    /// Text-only source badge after the project name (`LOCAL`, `GIT`, `SSH`, `GITHUB`).
    pub source_badge: Option<SourceBadge>,
    /// Entry screen: no sidebar toggle, passive `Start` breadcrumb, Review toggle disabled.
    pub entry: bool,
    pub menu_open: bool,

    pub sandbox_state: SandboxState,
    pub sandbox_icon: &'static str,
    pub sandbox_label_full: String,
    pub sandbox_label_compact: String,
    pub guard_mismatch: bool,
    pub sandbox_tooltip: String,

    pub connection_state: ConnectionState,
    pub connection_label_full: String,
    pub connection_label_compact: String,
    pub connection_tooltip: String,

    pub nav_expanded: bool,
    pub review_open: bool,
    pub review_unseen_pulse: bool,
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
        let backend_raw = guard.backend.as_deref();
        let backend_label = guard.backend_label();
        let health_guard = guard.health_guard.as_deref();
        let run_guard = guard.run_guard.as_deref();
        let guard_mismatch = guard.guard_mismatch;
        let effective_guard = guard.effective_guard.as_deref();
        let guard_is_on = guard.guard_on;

        let (sandbox_state, sandbox_icon, sandbox_label_full, sandbox_label_compact) = if !reachable
        {
            (
                SandboxState::Unreachable,
                icons::GPP_BAD,
                "sandbox unreachable".into(),
                "unreachable".into(),
            )
        } else if guard_is_on {
            let icon = if backend_raw.is_some() {
                icons::SHIELD_LOCK
            } else {
                icons::SHIELD
            };
            (
                SandboxState::GuardOn,
                icon,
                format!("{backend_label} - guard on"),
                "guard on".into(),
            )
        } else {
            (
                SandboxState::GuardOff,
                icons::GPP_MAYBE,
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
            let full = if model_name.is_empty() {
                "Live".into()
            } else {
                format!("Live - {model_name}")
            };
            (ConnectionState::Live, full, "Live".into())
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
        let ready = host.map(|h| h.provider_ready).unwrap_or(false);
        let mut conn_lines = vec![
            format!(
                "Surface: {} ({latency_str})",
                crate::endpoints::current().surface_base()
            ),
            format!("WebSocket: {ws_str}"),
            format!("Provider: {provider} / {model} (fast: {fast_model})"),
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
            entry: false,
            menu_open: false,
            sandbox_state,
            sandbox_icon,
            sandbox_label_full,
            sandbox_label_compact,
            guard_mismatch,
            sandbox_tooltip,
            connection_state,
            connection_label_full,
            connection_label_compact,
            connection_tooltip,
            nav_expanded: !nav_collapsed,
            review_open,
            review_unseen_pulse,
        }
    }

    /// Entry mode: the host may still report a project, but the window shows none.
    pub fn on_entry(mut self) -> Self {
        self.entry = true;
        self.has_project = false;
        self.project_name = ENTRY_CRUMB.into();
        self.project_meta = None;
        self.source_badge = None;
        self.project_tooltip = "No project open".into();
        self.review_open = false;
        self.review_unseen_pulse = false;
        self
    }
}

/// Left padding, menu trigger, and gap before the logo.
const MENU_PAD: f32 = 8.0;

/// Hit rect of the app menu trigger (28 x 28, left edge of the bar).
pub fn menu_trigger_rect(bar: Rect) -> Rect {
    Rect::from_center_size(
        Pos2::new(bar.left() + MENU_PAD + TOOL_BTN * 0.5, bar.center().y),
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
    pub left_w: f32,
    pub center_w: f32,
    pub right_w: f32,
    pub drag_gap: f32,
}

const TOOL_PAIR_GAP: f32 = 4.0;

/// Fixed right-zone width: Settings (28) + 4 + panel-right (28) + 8 + 3 caption buttons (3 * 46).
pub const RIGHT_ZONE_W: f32 = TOOL_BTN + TOOL_PAIR_GAP + TOOL_BTN + ITEM_GAP + CAPTION_BTN_W * 3.0;

/// Right-zone hit rects, left to right: `[Settings] [panel-right] [min][max][close]`.
/// The order is the same in every tier; only the left and center zones shrink.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RightZone {
    pub settings: Rect,
    pub panel_right: Rect,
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
    let panel_right = Rect::from_center_size(
        Pos2::new(minimize.left() - ITEM_GAP - TOOL_BTN * 0.5, cy),
        Vec2::splat(TOOL_BTN),
    );
    let settings = Rect::from_center_size(
        Pos2::new(panel_right.left() - TOOL_PAIR_GAP - TOOL_BTN * 0.5, cy),
        Vec2::splat(TOOL_BTN),
    );
    RightZone {
        settings,
        panel_right,
        minimize,
        maximize,
        close,
    }
}

fn approx_text_w(text: &str, font_size: f32) -> f32 {
    text.chars().count() as f32 * font_size * 0.56
}

/// Computes the responsive titlebar layout, dropping lower-priority elements in spec order
/// (project meta -> chip labels -> wordmark -> project width) whenever needed to preserve
/// `MIN_DRAG_GAP` (48 pt) of empty draggable bar.
pub fn compute_layout(model: &TitlebarModel, total_w: f32) -> TitlebarLayout {
    let t = tier(total_w);

    let mut show_wordmark = t != Tier::Narrow;
    let mut show_project_meta = t == Tier::Full && model.project_meta.is_some();
    let mut project_max_w: f32 = match t {
        Tier::Full => 260.0,
        Tier::Compact => 200.0,
        Tier::Narrow => 140.0,
    };
    let mut show_sandbox_label = t != Tier::Narrow;
    let mut show_connection_label = t != Tier::Narrow;
    let center_chips = t == Tier::Full;

    let right_w = RIGHT_ZONE_W;

    let measure = |show_wm: bool,
                   show_meta: bool,
                   proj_cap: f32,
                   show_sb_lbl: bool,
                   show_cn_lbl: bool|
     -> (f32, f32) {
        // Left zone: 8 + 28 menu + 8 + 18 logo + (8 + wordmark) + (10 + 28 panel-left) + 12
        // + project (+ 8 + badge).
        let mut lw = MENU_PAD + TOOL_BTN + ITEM_GAP + 18.0;
        if show_wm {
            lw += ITEM_GAP + approx_text_w("Petard", 14.0);
        }
        if !model.entry {
            lw += 10.0 + TOOL_BTN;
        }
        lw += ZONE_GAP;
        let name_w = approx_text_w(&model.project_name, 13.0)
            + model
                .source_badge
                .map(|b| 8.0 + approx_text_w(b.label(), 11.0))
                .unwrap_or(0.0);
        let meta_w = if show_meta {
            model
                .project_meta
                .as_deref()
                .map(|m| 8.0 + approx_text_w(m, 12.0))
                .unwrap_or(0.0)
        } else {
            0.0
        };
        lw += (name_w + meta_w).min(proj_cap);

        // Center zone: sandbox chip + 8 + connection chip.
        let sb_text = if t == Tier::Full {
            model.sandbox_label_full.as_str()
        } else {
            model.sandbox_label_compact.as_str()
        };
        let cn_text = if t == Tier::Full {
            model.connection_label_full.as_str()
        } else {
            model.connection_label_compact.as_str()
        };
        let sb_w = 18.0
            + if show_sb_lbl {
                5.0 + approx_text_w(sb_text, 12.0)
            } else {
                0.0
            };
        let cn_w = 10.0
            + if show_cn_lbl {
                6.0 + approx_text_w(cn_text, 12.0)
            } else {
                0.0
            };
        let cw = sb_w + ITEM_GAP + cn_w;
        (lw, cw)
    };

    let (mut left_w, mut center_w) = measure(
        show_wordmark,
        show_project_meta,
        project_max_w,
        show_sandbox_label,
        show_connection_label,
    );
    let mut drag_gap = total_w - left_w - center_w - right_w - 16.0;

    // Enforce MIN_DRAG_GAP in spec drop order: project meta -> chip labels -> wordmark -> project width.
    if drag_gap < MIN_DRAG_GAP && show_project_meta {
        show_project_meta = false;
        (left_w, center_w) = measure(
            show_wordmark,
            show_project_meta,
            project_max_w,
            show_sandbox_label,
            show_connection_label,
        );
        drag_gap = total_w - left_w - center_w - right_w - 16.0;
    }
    if drag_gap < MIN_DRAG_GAP && (show_sandbox_label || show_connection_label) {
        show_sandbox_label = false;
        show_connection_label = false;
        (left_w, center_w) = measure(
            show_wordmark,
            show_project_meta,
            project_max_w,
            show_sandbox_label,
            show_connection_label,
        );
        drag_gap = total_w - left_w - center_w - right_w - 16.0;
    }
    if drag_gap < MIN_DRAG_GAP && show_wordmark {
        show_wordmark = false;
        (left_w, center_w) = measure(
            show_wordmark,
            show_project_meta,
            project_max_w,
            show_sandbox_label,
            show_connection_label,
        );
        drag_gap = total_w - left_w - center_w - right_w - 16.0;
    }
    if drag_gap < MIN_DRAG_GAP {
        let deficit = MIN_DRAG_GAP - drag_gap;
        project_max_w = (project_max_w - deficit).max(40.0);
        (left_w, center_w) = measure(
            show_wordmark,
            show_project_meta,
            project_max_w,
            show_sandbox_label,
            show_connection_label,
        );
        drag_gap = total_w - left_w - center_w - right_w - 16.0;
    }

    TitlebarLayout {
        tier: t,
        show_wordmark,
        show_project_meta,
        project_max_w,
        show_sandbox_label,
        show_connection_label,
        center_chips,
        left_w,
        center_w,
        right_w,
        drag_gap: drag_gap.max(0.0),
    }
}

/// Right-click titlebar item; it closes the app (through the close guard), not the project.
pub const EXIT_MENU_LABEL: &str = "Exit    Alt+F4";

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

    bar_resp.context_menu(|ui| {
        ui.set_min_width(180.0);
        if ui
            .add_enabled(maximized, egui::Button::new("Restore"))
            .clicked()
        {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Maximized(false));
            ui.close_menu();
        }
        if ui.button("Minimize").clicked() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
            ui.close_menu();
        }
        if ui
            .add_enabled(!maximized, egui::Button::new("Maximize"))
            .clicked()
        {
            ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(true));
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Settings    Ctrl+,").clicked() {
            actions.push(TitlebarAction::OpenSettings);
            ui.close_menu();
        }
        if ui.button("Copy diagnostics").clicked() {
            actions.push(TitlebarAction::CopyDiagnostics);
            ui.close_menu();
        }
        ui.separator();
        if ui.button(EXIT_MENU_LABEL).clicked() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
            ui.close_menu();
        }
    });

    let active_ink = if focused {
        t.ink
    } else {
        t.muted.gamma_multiply(0.7)
    };
    let active_muted = if focused {
        t.muted
    } else {
        t.muted.gamma_multiply(0.7)
    };

    // 2. Left zone: menu trigger, logo (18 pt), optional wordmark, panel-left toggle, project.
    let cy = bar_rect.center().y;
    let mut x = menu_rect.right() + ITEM_GAP;

    let logo_aspect = {
        let s = logo.size_vec2();
        if s.y > 0.0 {
            s.x / s.y
        } else {
            1.0
        }
    };
    let logo_h = brand::TITLEBAR_LOGO_HEIGHT_PT;
    let logo_w = (logo_h * logo_aspect).round();
    let logo_rect =
        Rect::from_center_size(Pos2::new(x + logo_w * 0.5, cy), Vec2::new(logo_w, logo_h));
    egui::Image::new(logo)
        .tint(if focused {
            Color32::WHITE
        } else {
            Color32::from_white_alpha(180)
        })
        .paint_at(ui, logo_rect);
    let logo_resp = ui.interact(logo_rect, ui.id().with("tb_logo"), Sense::hover());
    if !layout.show_wordmark {
        logo_resp.on_hover_text("Petard");
    }
    x = logo_rect.right();

    if layout.show_wordmark {
        x += ITEM_GAP;
        let galley =
            ui.painter()
                .layout_no_wrap("Petard".into(), FontId::proportional(14.0), active_ink);
        let wm_size = galley.size();
        let wm_rect = Rect::from_min_size(Pos2::new(x, cy - wm_size.y * 0.5), wm_size);
        ui.painter().galley(wm_rect.left_top(), galley, active_ink);
        // Subtle bold weight pass (+0.35 px horizontal) matching strong wordmark.
        let galley_b =
            ui.painter()
                .layout_no_wrap("Petard".into(), FontId::proportional(14.0), active_ink);
        ui.painter().galley(
            wm_rect.left_top() + Vec2::new(0.4, 0.0),
            galley_b,
            active_ink,
        );
        ui.interact(wm_rect, ui.id().with("tb_wordmark"), Sense::hover())
            .on_hover_text(format!(
                "Petard {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("PETARD_GIT_SHA")
            ));
        x = wm_rect.right();
    }

    // `panel-left` sidebar toggle (there is no rail on Entry).
    if !model.entry {
        x += 10.0;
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
    }
    x += ZONE_GAP;

    // Project identity (passive hover-only so dragging over it still moves the window).
    let proj_start_x = x;
    let proj_max_right =
        (proj_start_x + layout.project_max_w).min(bar_rect.right() - layout.right_w - 16.0);
    let proj_avail = (proj_max_right - proj_start_x).max(24.0);
    let proj_color = if model.has_project {
        active_ink
    } else {
        active_muted
    };
    let badge = model.source_badge.map(|b| {
        let color = if focused {
            b.color(t)
        } else {
            b.color(t).gamma_multiply(0.7)
        };
        let galley = ui
            .painter()
            .layout_no_wrap(b.label().into(), FontId::monospace(11.0), color);
        (galley, color)
    });
    let badge_w = badge.as_ref().map(|(g, _)| 8.0 + g.size().x).unwrap_or(0.0);
    let name_avail = if proj_avail - badge_w >= 40.0 {
        proj_avail - badge_w
    } else {
        proj_avail
    };
    let mut name_text = model.project_name.clone();
    let mut name_galley =
        ui.painter()
            .layout_no_wrap(name_text.clone(), FontId::proportional(13.0), proj_color);
    if name_galley.size().x > name_avail {
        name_text = truncate_to_width(ui, &model.project_name, 13.0, name_avail);
        name_galley =
            ui.painter()
                .layout_no_wrap(name_text, FontId::proportional(13.0), proj_color);
    }
    let name_w = name_galley.size().x;
    let name_h = name_galley.size().y;
    ui.painter()
        .galley(Pos2::new(x, cy - name_h * 0.5), name_galley, proj_color);
    x += name_w;

    if let Some((g, color)) = badge {
        let size = g.size();
        if x + 8.0 + size.x <= proj_max_right {
            ui.painter()
                .galley(Pos2::new(x + 8.0, cy - size.y * 0.5), g, color);
            x += 8.0 + size.x;
        }
    }

    if layout.show_project_meta {
        if let Some(meta) = &model.project_meta {
            let rem = proj_max_right - (x + 8.0);
            if rem > 24.0 {
                let meta_text = truncate_to_width(ui, meta, 12.0, rem);
                let meta_galley = ui.painter().layout_no_wrap(
                    meta_text,
                    FontId::proportional(12.0),
                    active_muted,
                );
                let mh = meta_galley.size().y;
                let mw = meta_galley.size().x;
                ui.painter()
                    .galley(Pos2::new(x + 8.0, cy - mh * 0.5), meta_galley, active_muted);
                x += 8.0 + mw;
            }
        }
    }
    let proj_rect = Rect::from_min_max(
        Pos2::new(proj_start_x, bar_rect.top() + 4.0),
        Pos2::new(x.max(proj_start_x + 12.0), bar_rect.bottom() - 4.0),
    );
    ui.interact(proj_rect, ui.id().with("tb_project"), Sense::hover())
        .on_hover_text(&model.project_tooltip);
    let left_end_x = x;

    // 3. Right zone: [Settings] [panel-right] [min][max][close].
    let RightZone {
        settings: gear_rect,
        panel_right: right_toggle_rect,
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
        icons::paint_settings_gear,
    )
    .clicked()
    {
        actions.push(TitlebarAction::OpenSettings);
    }

    if model.entry {
        // Shown disabled so the right zone keeps its fixed width and order.
        let resp = ui.interact(
            right_toggle_rect,
            ui.id().with("tb_panel_right"),
            Sense::hover(),
        );
        icons::panel_toggle(
            ui.painter(),
            right_toggle_rect.center(),
            false,
            false,
            t.muted.gamma_multiply(0.35),
        );
        resp.on_hover_text(ENTRY_REVIEW_TOOLTIP);
    } else if tool_icon_button(
        ui,
        t,
        right_toggle_rect,
        "tb_panel_right",
        "Toggle review pane (Ctrl+Alt+B)",
        false,
        focused,
        |p, c, col| {
            icons::panel_toggle(p, c, false, model.review_open, col);
            if model.review_unseen_pulse {
                p.circle_filled(c + Vec2::new(8.5, -7.0), 3.0, t.purple);
            }
        },
    )
    .clicked()
    {
        actions.push(TitlebarAction::ToggleReview);
    }
    let right_start_x = gear_rect.left();

    // 4. Center zone: Sandbox chip + Connection chip.
    let sb_color = match model.sandbox_state {
        SandboxState::GuardOn if !model.guard_mismatch => t.cyan,
        SandboxState::GuardOn | SandboxState::GuardOff => t.amber,
        SandboxState::Unreachable => t.danger,
    };
    let sb_label = if !layout.show_sandbox_label {
        None
    } else if layout.tier == Tier::Full {
        Some(model.sandbox_label_full.as_str())
    } else {
        Some(model.sandbox_label_compact.as_str())
    };
    let cn_dot_color = match model.connection_state {
        ConnectionState::Live => t.ok,
        ConnectionState::Reconnecting | ConnectionState::DirectHost => t.amber,
        ConnectionState::Offline => t.danger,
    };
    let cn_label = if !layout.show_connection_label {
        None
    } else if layout.tier == Tier::Full {
        Some(model.connection_label_full.as_str())
    } else {
        Some(model.connection_label_compact.as_str())
    };

    let sb_galley = sb_label.map(|s| {
        ui.painter()
            .layout_no_wrap(s.into(), FontId::proportional(12.0), sb_color)
    });
    let cn_galley = cn_label.map(|s| {
        ui.painter()
            .layout_no_wrap(s.into(), FontId::proportional(12.0), active_ink)
    });

    let sb_w = 16.0 + sb_galley.as_ref().map(|g| 5.0 + g.size().x).unwrap_or(0.0);
    let cn_w = 8.0 + cn_galley.as_ref().map(|g| 6.0 + g.size().x).unwrap_or(0.0);
    let chips_w = sb_w + ITEM_GAP + cn_w;

    let min_center_x = left_end_x + 16.0;
    let max_center_x = (right_start_x - 16.0 - chips_w).max(min_center_x);
    let center_x = if layout.center_chips {
        let ideal = bar_rect.center().x - chips_w * 0.5;
        if ideal >= min_center_x && ideal <= max_center_x {
            ideal
        } else {
            min_center_x
        }
    } else {
        min_center_x
    };

    if center_x + chips_w <= right_start_x - 8.0 {
        // Sandbox chip.
        let sb_rect = Rect::from_min_size(Pos2::new(center_x, cy - 12.0), Vec2::new(sb_w, 24.0));
        let sb_resp = ui
            .interact(sb_rect, ui.id().with("tb_sandbox_chip"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(&model.sandbox_tooltip);
        ui.painter().text(
            Pos2::new(sb_rect.left() + 8.0, cy),
            Align2::CENTER_CENTER,
            model.sandbox_icon,
            FontId::proportional(15.0),
            sb_color,
        );
        if let Some(g) = sb_galley {
            let gh = g.size().y;
            ui.painter()
                .galley(Pos2::new(sb_rect.left() + 21.0, cy - gh * 0.5), g, sb_color);
        }
        if sb_resp.hovered() {
            ui.painter().line_segment(
                [
                    Pos2::new(sb_rect.left(), sb_rect.bottom() - 1.0),
                    Pos2::new(sb_rect.right(), sb_rect.bottom() - 1.0),
                ],
                Stroke::new(1.0_f32, t.border),
            );
        }
        if sb_resp.clicked() {
            actions.push(TitlebarAction::OpenConnectionSettings);
        }

        // Connection chip.
        let cn_rect = Rect::from_min_size(
            Pos2::new(sb_rect.right() + ITEM_GAP, cy - 12.0),
            Vec2::new(cn_w, 24.0),
        );
        let cn_resp = ui
            .interact(cn_rect, ui.id().with("tb_conn_chip"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(&model.connection_tooltip);
        ui.painter()
            .circle_filled(Pos2::new(cn_rect.left() + 4.0, cy), 3.5, cn_dot_color);
        if let Some(g) = cn_galley {
            let gh = g.size().y;
            ui.painter().galley(
                Pos2::new(cn_rect.left() + 14.0, cy - gh * 0.5),
                g,
                active_ink,
            );
        }
        if cn_resp.hovered() {
            ui.painter().line_segment(
                [
                    Pos2::new(cn_rect.left(), cn_rect.bottom() - 1.0),
                    Pos2::new(cn_rect.right(), cn_rect.bottom() - 1.0),
                ],
                Stroke::new(1.0_f32, t.border),
            );
        }
        if cn_resp.clicked() {
            actions.push(TitlebarAction::OpenConnectionSettings);
        }
    }

    // 5. Quiet 1 px bottom hairline matching the sidebar rail border.
    ui.painter().line_segment(
        [
            Pos2::new(bar_rect.left(), bar_rect.bottom() - 0.5),
            Pos2::new(bar_rect.right(), bar_rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );

    actions
}

fn truncate_to_width(ui: &Ui, text: &str, font_size: f32, max_w: f32) -> String {
    let full =
        ui.painter()
            .layout_no_wrap(text.into(), FontId::proportional(font_size), Color32::WHITE);
    if full.size().x <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().collect::<String>() + "...";
        let w = ui
            .painter()
            .layout_no_wrap(cand, FontId::proportional(font_size), Color32::WHITE)
            .size()
            .x;
        if w <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "...".into()
    } else {
        chars[..lo].iter().collect::<String>() + "..."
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
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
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
                    t.bg_deep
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
                model: "grok-4".into(),
                fast_model: "grok-4-fast-non-reasoning".into(),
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

        for w in [760.0_f32, 899.0, 900.0, 1279.0, 1280.0] {
            let l = compute_layout(&model, w);
            assert!(
                l.drag_gap >= MIN_DRAG_GAP - 0.5,
                "width {w} violated MIN_DRAG_GAP: got {}",
                l.drag_gap
            );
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
        assert_eq!(m_off.sandbox_icon, icons::GPP_BAD);
        assert_eq!(m_off.connection_state, ConnectionState::Offline);
        assert_eq!(m_off.connection_label_full, "Offline");
        assert!(!m_off.sandbox_label_full.contains("ISOLATED"));

        // Guard off -> amber GPP_MAYBE.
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
        assert_eq!(m_guard_off.sandbox_icon, icons::GPP_MAYBE);
        assert_eq!(m_guard_off.sandbox_label_full, "docker - guard off");

        // Guard on + docker -> SHIELD_LOCK, "docker - guard on".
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
        assert_eq!(m_on.sandbox_icon, icons::SHIELD_LOCK);
        assert_eq!(m_on.sandbox_label_full, "docker - guard on");
        assert!(!m_on.guard_mismatch);

        // Backend unknown -> SHIELD, "sandbox - guard on".
        let m_unk = TitlebarModel::from_state(
            &s_on,
            &IrFeedState::default(),
            &bus,
            ReviewMode::Docked,
            false,
            false,
        );
        assert_eq!(m_unk.sandbox_icon, icons::SHIELD);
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

        // Click on Settings gear (left of panel-right): minimize starts at 1280 - 3*46 = 1142,
        // panel-right center is 1142 - 8 - 14 = 1120, gear center is 1120 - 14 - 4 - 14 = 1088.
        let gear_pos = Pos2::new(1088.0, 20.0);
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
            let order = [z.settings, z.panel_right, z.minimize, z.maximize, z.close];
            for pair in order.windows(2) {
                assert!(
                    pair[0].right() <= pair[1].left() + 0.01,
                    "width {w}: right zone must read [Settings][panel-right][min][max][close]"
                );
            }
            assert!((z.panel_right.right() + ITEM_GAP - z.minimize.left()).abs() < 0.01);
            assert!((z.settings.right() + TOOL_PAIR_GAP - z.panel_right.left()).abs() < 0.01);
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
                (z.panel_right.center(), TitlebarAction::ToggleReview),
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
    fn t1_menu_trigger_is_left_of_logo_and_wins_click_without_drag() {
        let ctx = egui::Context::default();
        let logo = dummy_logo(&ctx);
        let model = demo_model();
        let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, TITLEBAR_H));
        let trigger = menu_trigger_rect(bar);
        assert_eq!(trigger.size(), Vec2::splat(TOOL_BTN));
        assert!((trigger.left() - 8.0).abs() < 0.01);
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
                assert!(l.left_w >= MENU_PAD + TOOL_BTN + ITEM_GAP + 18.0);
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
        let (acts, _) = gesture(&ctx, &logo, &entry, z.panel_right.center(), None, 2.0);
        assert!(acts.is_empty(), "panel-right is disabled on Entry");
        let _ = run_titlebar_frame(&ctx, &logo, &workspace, vec![], false, 2.8);
        let (acts, _) = gesture(&ctx, &logo, &workspace, z.panel_right.center(), None, 3.0);
        assert_eq!(acts, vec![TitlebarAction::ToggleReview]);
    }

    #[test]
    fn t4_panel_right_disabled_on_entry_has_tooltip() {
        assert_eq!(
            ENTRY_REVIEW_TOOLTIP,
            "Open a project to use the Review pane"
        );
        let entry = demo_model().on_entry();
        assert!(!entry.review_open && !entry.review_unseen_pulse);
        assert_eq!(EXIT_MENU_LABEL, "Exit    Alt+F4");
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
        // Workspace panel-left sits at 8 + 28 + 8 + 18 + 8 + wordmark + 10.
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
}
