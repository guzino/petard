// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

//! Petard native shell: mockup chrome + host status + Console nav (WS logs) + Agents chat + IR graph.

mod brand;
mod bus;
mod chat;
mod icons;
mod ir_graph;
mod review;
mod theme;
mod transport;

use brand::BrandLogo;
use bus::{BusState, LogTone};
use chat::ChatState;
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Layout, RichText, Sense, Stroke, TextureHandle, Ui,
    Vec2,
};
use ir_graph::{IrFeedState, IrViewState};
use review::{ReviewAction, ReviewFeedState, ReviewViewState};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use theme::Tokens;
use transport::{
    BottomBarContext, BottomBarState, LatestSnapshotInfo, RunControlStore, TransportUiEffect,
};

/// OS-visible application name and eframe persistence ID.
pub const APP_NAME: &str = "Petard";
/// Legacy app ID used prior to renaming `Petard IDE` -> `Petard` (migrated safely on startup).
pub const LEGACY_APP_NAME: &str = "Petard IDE";

#[derive(Debug, Clone, Default, Deserialize)]
struct HostStatus {
    #[serde(default)]
    status: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    last_error: Option<String>,
}

#[derive(Debug, Clone)]
struct StatusSnapshot {
    source: String,
    host: Option<HostStatus>,
    error: Option<String>,
}

impl Default for StatusSnapshot {
    fn default() -> Self {
        Self {
            source: String::new(),
            host: None,
            error: Some("not polled yet".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavId {
    IrGraph,
    Memory,
    Facts,
    Agents,
    Console,
}

const NAV_WIDTH_EXPANDED: f32 = 180.0;
const NAV_WIDTH_COLLAPSED: f32 = 64.0;
const NAV_AUTO_COLLAPSE_WIDTH: f32 = 1020.0;

const NAV_RAIL_BG: Color32 = Color32::from_rgb(0x0E, 0x11, 0x17);
// Left-to-right gradient stops sampled from `media/menu-design.png` (selected IR Graph pill):
// brighter purple-violet on the left fading smoothly to dimmer dark slate-indigo on the right.
const NAV_ITEM_SELECTED_FILL_LEFT: Color32 = Color32::from_rgb(0x23, 0x1E, 0x4A);
const NAV_ITEM_SELECTED_FILL_RIGHT: Color32 = Color32::from_rgb(0x17, 0x16, 0x30);
const NAV_ITEM_SELECTED_BORDER_LEFT: Color32 = Color32::from_rgb(0x5A, 0x44, 0x9C);
const NAV_ITEM_SELECTED_BORDER_RIGHT: Color32 = Color32::from_rgb(0x24, 0x23, 0x40);
const NAV_ITEM_SELECTED_ICON: Color32 = Color32::from_rgb(0x8E, 0x6B, 0xFF);
const NAV_ITEM_SELECTED_TEXT: Color32 = Color32::from_rgb(0xF2, 0xF5, 0xFA);
const NAV_ITEM_HOVER_FILL: Color32 = Color32::from_rgb(0x14, 0x18, 0x22);
const NAV_ITEM_HOVER_BORDER: Color32 = Color32::from_rgb(0x23, 0x2A, 0x38);
const NAV_ITEM_IDLE_INK: Color32 = Color32::from_rgb(0x9A, 0xA4, 0xB8);

#[allow(dead_code)]
fn is_nav_collapsed(pref: Option<bool>, window_width: f32) -> bool {
    pref.unwrap_or(window_width < NAV_AUTO_COLLAPSE_WIDTH)
}

const CONSOLE_FLASH_SECS: f32 = 1.2;

#[derive(Debug, Clone)]
struct ConsoleFlash {
    op_id: String,
    tool: String,
    started_at: Instant,
    scrolled: bool,
}

impl ConsoleFlash {
    fn new(op_id: String, tool: String) -> Self {
        Self {
            op_id,
            tool,
            started_at: Instant::now(),
            scrolled: false,
        }
    }

    fn matches(&self, line: &bus::LogLine) -> bool {
        if !self.op_id.is_empty() && line.message.contains(&self.op_id) {
            return true;
        }
        !self.tool.is_empty()
            && line
                .message
                .to_ascii_lowercase()
                .contains(&self.tool.to_ascii_lowercase())
    }

    fn intensity(&self) -> f32 {
        let elapsed = self.started_at.elapsed().as_secs_f32();
        if elapsed >= CONSOLE_FLASH_SECS {
            0.0
        } else {
            1.0 - (elapsed / CONSOLE_FLASH_SECS)
        }
    }
}

struct PetardApp {
    tokens: Tokens,
    logo: BrandLogo,
    nav: NavId,
    /// `None` means responsive auto-collapse below `NAV_AUTO_COLLAPSE_WIDTH` (or 1400 px when
    /// Review is Expanded).
    nav_collapsed: Option<bool>,
    status: Arc<Mutex<StatusSnapshot>>,
    bus: Arc<Mutex<BusState>>,
    chat: Arc<Mutex<ChatState>>,
    ir_feed: Arc<Mutex<IrFeedState>>,
    ir_view: IrViewState,
    review_feed: Arc<Mutex<ReviewFeedState>>,
    review_dirty: Arc<AtomicBool>,
    review_view: ReviewViewState,
    run_store: Arc<Mutex<RunControlStore>>,
    transport_ui: BottomBarState,
    focus_chat_composer: bool,
    settings_notice_until: Option<Instant>,
    console_flash: Option<ConsoleFlash>,
    chat_draft: String,
    last_poll: Option<Instant>,
}

impl PetardApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let tokens = Tokens::default();
        egui_material_icons::initialize(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx, &tokens);
        let logo = BrandLogo::new(&cc.egui_ctx);
        let status = Arc::new(Mutex::new(StatusSnapshot::default()));
        let bus = Arc::new(Mutex::new(BusState::default()));
        let chat = Arc::new(Mutex::new(ChatState::default()));
        let ir_feed = Arc::new(Mutex::new(IrFeedState::default()));
        let review_feed = Arc::new(Mutex::new(ReviewFeedState::default()));
        let review_dirty = Arc::new(AtomicBool::new(false));
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let host_up = Arc::new(Mutex::new(false));
        spawn_status_poller(
            Arc::clone(&status),
            Arc::clone(&chat),
            Arc::clone(&host_up),
            Arc::clone(&run_store),
            Some(cc.egui_ctx.clone()),
        );
        bus::spawn_bus_poller(
            Arc::clone(&bus),
            host_up,
            Arc::clone(&review_dirty),
            Arc::clone(&run_store),
            Some(cc.egui_ctx.clone()),
        );
        ir_graph::spawn_ir_poller(Arc::clone(&ir_feed));
        review::spawn_review_poller(Arc::clone(&review_feed), Arc::clone(&review_dirty));
        let mut review_view = ReviewViewState::default();
        if let Some(storage) = cc.storage {
            review_view.load_from_storage(storage);
        }
        Self {
            tokens,
            logo,
            nav: start_nav_from_env(),
            nav_collapsed: None,
            status,
            bus,
            chat,
            ir_feed,
            ir_view: IrViewState::default(),
            review_feed,
            review_dirty,
            review_view,
            run_store,
            transport_ui: BottomBarState::default(),
            focus_chat_composer: false,
            settings_notice_until: None,
            console_flash: None,
            chat_draft: String::new(),
            last_poll: None,
        }
    }

    fn snapshot(&self) -> StatusSnapshot {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn bus_snapshot(&self) -> BusState {
        self.bus.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn chat_snapshot(&self) -> ChatState {
        self.chat.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn ir_snapshot(&self) -> IrFeedState {
        self.ir_feed.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl eframe::App for PetardApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.review_view.save_to_storage(storage);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Keep console log lines live without busy-looping.
        if self
            .last_poll
            .map(|t| t.elapsed() > Duration::from_millis(400))
            .unwrap_or(true)
        {
            self.last_poll = Some(Instant::now());
            ctx.request_repaint_after(Duration::from_millis(400));
        }

        let snap = self.snapshot();
        let bus = self.bus_snapshot();
        let chat = self.chat_snapshot();
        let ir_feed = self.ir_snapshot();
        let t = &self.tokens;

        let collapsed = review::should_collapse_nav(
            self.nav_collapsed,
            ctx.screen_rect().width(),
            self.review_view.mode,
        );
        handle_sidebar_shortcut(ctx, collapsed, &mut self.nav_collapsed);

        egui::TopBottomPanel::top("top_bar")
            .exact_height(52.0)
            .frame(Frame::NONE.fill(t.bg_deep).inner_margin(egui::Margin::symmetric(14, 8)))
            .show(ctx, |ui| {
                let logo_tex = self.logo.texture(ctx);
                draw_title_bar(
                    ui,
                    t,
                    &snap,
                    logo_tex,
                    collapsed,
                    &mut self.nav_collapsed,
                    &mut self.settings_notice_until,
                );
            });

        let shortcut_effect = transport::handle_shortcuts(
            ctx,
            &mut self.transport_ui,
            &self.run_store,
            &self.review_dirty,
        );
        if shortcut_effect == TransportUiEffect::FocusComposer {
            self.nav = NavId::Agents;
            self.focus_chat_composer = true;
        }

        let bar_ctx = BottomBarContext {
            latest_snapshot: extract_latest_snapshot(&self.review_feed),
            live_target_labels: extract_live_target_labels(&ir_feed),
        };
        let (bar_effect, _bar_report) = transport::show_bottom_bar(
            ctx,
            t,
            &mut self.transport_ui,
            &self.run_store,
            &self.review_dirty,
            &bar_ctx,
        );
        if bar_effect == TransportUiEffect::FocusComposer {
            self.nav = NavId::Agents;
            self.focus_chat_composer = true;
        }

        let collapsed = review::should_collapse_nav(
            self.nav_collapsed,
            ctx.screen_rect().width(),
            self.review_view.mode,
        );
        let nav_width = if collapsed {
            NAV_WIDTH_COLLAPSED
        } else {
            NAV_WIDTH_EXPANDED
        };
        let nav_resp = egui::SidePanel::left("nav")
            .exact_width(nav_width)
            .resizable(false)
            .frame(
                Frame::NONE
                    .fill(NAV_RAIL_BG)
                    .inner_margin(egui::Margin::symmetric(10, 12)),
            )
            .show(ctx, |ui| {
                draw_nav(ui, t, &mut self.nav, collapsed);
            });
        // Quiet 1 px right border separating the rail from the page canvas.
        let nav_rect = nav_resp.response.rect;
        ctx.layer_painter(nav_resp.response.layer_id).line_segment(
            [
                egui::pos2(nav_rect.right() - 0.5, nav_rect.top()),
                egui::pos2(nav_rect.right() - 0.5, nav_rect.bottom()),
            ],
            Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
        );

        let live_target_attached = ir_feed
            .graph
            .as_ref()
            .and_then(|g| g.active_process_id.as_ref())
            .is_some();

        let review_actions = review::show_review_panel(
            ctx,
            t,
            nav_width,
            live_target_attached,
            &mut self.review_view,
            &self.review_feed,
        );
        if !review_actions.is_empty() {
            let (tree_hash, scope) = self
                .review_feed
                .lock()
                .map(|g| {
                    (
                        g.projection
                            .as_ref()
                            .map(|p| p.tree_hash.clone())
                            .unwrap_or_default(),
                        g.query.scope,
                    )
                })
                .unwrap_or_default();
            for act in review_actions {
                match act {
                    ReviewAction::JumpToIrNode(id) => {
                        self.nav = NavId::IrGraph;
                        ir_graph::reveal_node(&mut self.ir_view, &id);
                    }
                    ReviewAction::JumpToConsoleOp { op_id, tool } => {
                        self.nav = NavId::Console;
                        self.console_flash = Some(ConsoleFlash::new(op_id, tool));
                    }
                    other => {
                        self.review_view.dispatch_http_action(
                            other,
                            tree_hash.clone(),
                            scope,
                            &self.review_dirty,
                        );
                    }
                }
            }
        }

        // Dock composer above the footer as its own panel so egui reserves height and
        // the rounded frame cannot be clipped by the CentralPanel/footer boundary.
        if self.nav == NavId::Agents {
            egui::TopBottomPanel::bottom("agents_composer")
                .exact_height(128.0)
                .frame(
                    Frame::NONE
                        .fill(t.bg_deep)
                        .inner_margin(egui::Margin {
                            left: 12,
                            right: 12,
                            top: 8,
                            bottom: 16,
                        }),
                )
                .show(ctx, |ui| {
                    let focus_now = std::mem::take(&mut self.focus_chat_composer);
                    draw_agents_composer(
                        ui,
                        t,
                        &chat,
                        &mut self.chat_draft,
                        Arc::clone(&self.chat),
                        focus_now,
                    );
                });
        }

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(t.bg_deep).inner_margin(egui::Margin::same(12)))
            .show(ctx, |ui| {
                // Pages sit flush on --bg-deep (no nested panel card).
                match self.nav {
                    NavId::Agents => draw_agents_chat(ui, t, &chat, Arc::clone(&self.chat)),
                    NavId::IrGraph => ir_graph::draw_ir_panel(
                        ui,
                        t,
                        "SEMANTIC IR GRAPH",
                        &ir_feed,
                        &mut self.ir_view,
                    ),
                    NavId::Console => draw_console(ui, t, &bus, &mut self.console_flash),
                    other => draw_nav_stub(ui, t, other),
                }
            });
    }
}

fn start_nav_from_env() -> NavId {
    match std::env::var("PETARD_UI_NAV")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "console" => NavId::Console,
        "agents" => NavId::Agents,
        "memory" => NavId::Memory,
        "facts" => NavId::Facts,
        _ => NavId::IrGraph,
    }
}

fn handle_sidebar_shortcut(
    ctx: &egui::Context,
    collapsed: bool,
    nav_collapsed: &mut Option<bool>,
) -> bool {
    if ctx.wants_keyboard_input() {
        return false;
    }
    let toggled = ctx.input_mut(|i| {
        i.modifiers.command
            && !i.modifiers.alt
            && !i.modifiers.shift
            && i.consume_key(egui::Modifiers::COMMAND, egui::Key::B)
    });
    if toggled {
        *nav_collapsed = Some(!collapsed);
    }
    toggled
}

fn draw_title_bar(
    ui: &mut Ui,
    t: &Tokens,
    snap: &StatusSnapshot,
    logo: &TextureHandle,
    collapsed: bool,
    nav_collapsed: &mut Option<bool>,
    settings_notice_until: &mut Option<Instant>,
) {
    let bar_rect = ui.max_rect();
    // Exclude window controls (3 x 46) + Settings gear button + spacing from titlebar drag rect.
    const CTRL_W: f32 = 46.0 * 3.0 + 44.0;
    let mut drag_left = bar_rect.left();

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.add(
            egui::Image::new(logo)
                .max_height(brand::TITLEBAR_LOGO_HEIGHT_PT)
                .maintain_aspect_ratio(true),
        );

        let toggle_resp = titlebar_sidebar_toggle_btn(ui, t, !collapsed);
        drag_left = toggle_resp.rect.right() + 4.0;
        if toggle_resp.clicked() {
            *nav_collapsed = Some(!collapsed);
        }

        ui.add_space(6.0);

        let session = snap
            .host
            .as_ref()
            .map(|h| {
                if h.session_id.is_empty() {
                    "Session -".into()
                } else {
                    format!("Session {}", h.session_id)
                }
            })
            .unwrap_or_else(|| "Session -".into());
        ui.label(RichText::new(session).color(t.purple).size(13.0));

        badge(ui, "ISOLATED", t.purple, t.bg_elevated);

        let (sandbox_label, active) = match &snap.host {
            Some(h) if h.ok || !h.status.is_empty() => {
                let label = if h.status == "running" {
                    "Sandbox active"
                } else {
                    "Sandbox"
                };
                (format!("{label} · {}", display_status(h)), true)
            }
            _ => ("Sandbox - offline".into(), false),
        };
        let border = if active { t.cyan } else { t.muted };
        framed_chip(ui, &sandbox_label, border, t.bg_elevated, t.ink, active.then_some(t.ok));

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            draw_window_controls(ui, t);

            ui.add_space(4.0);
            if titlebar_settings_btn(ui, t, settings_notice_until.is_some()).clicked() {
                *settings_notice_until = Some(Instant::now() + Duration::from_secs(2));
            }
            if let Some(until) = *settings_notice_until {
                if Instant::now() < until {
                    ui.label(
                        RichText::new("Settings (stub)")
                            .color(t.muted)
                            .size(11.5),
                    );
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                } else {
                    *settings_notice_until = None;
                }
            }

            let ping = if let Some(err) = &snap.error {
                RichText::new(format!("host: {err}")).color(t.danger).size(12.0)
            } else if let Some(h) = &snap.host {
                let detail = h
                    .last_error
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" · err: {s}"))
                    .unwrap_or_default();
                RichText::new(format!(
                    "{} · {} · via {}{}",
                    display_status(h),
                    if h.provider.is_empty() {
                        "provider?"
                    } else {
                        h.provider.as_str()
                    },
                    snap.source,
                    detail
                ))
                .color(t.muted)
                .size(12.0)
            } else {
                RichText::new("host: …").color(t.muted).size(12.0)
            };
            ui.label(ping);
        });
    });

    // Drag / double-click maximize on the header, excluding interactive left/right controls.
    let drag_rect = egui::Rect::from_min_max(
        egui::pos2(drag_left, bar_rect.top()),
        egui::pos2(bar_rect.right() - CTRL_W, bar_rect.bottom()),
    );
    let drag = ui.interact(
        drag_rect,
        ui.id().with("title_drag"),
        Sense::click_and_drag(),
    );
    if drag.double_clicked() {
        let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
    } else if drag.drag_started_by(egui::PointerButton::Primary) {
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

#[derive(Clone, Copy)]
enum WinBtn {
    Minimize,
    Maximize,
    Restore,
    Close,
}

fn draw_window_controls(ui: &mut Ui, t: &Tokens) {
    // right_to_left: close first (far right), then max/restore, then minimize.
    let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
    if window_btn(ui, WinBtn::Close, t).clicked() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
    }
    let max_kind = if maximized {
        WinBtn::Restore
    } else {
        WinBtn::Maximize
    };
    if window_btn(ui, max_kind, t).clicked() {
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
    }
    if window_btn(ui, WinBtn::Minimize, t).clicked() {
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }
}

fn window_btn(ui: &mut Ui, kind: WinBtn, t: &Tokens) -> egui::Response {
    let size = Vec2::new(46.0, 32.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let hover = response.hovered();
    let fill = match (kind, hover) {
        (WinBtn::Close, true) => Color32::from_rgb(0xC4, 0x2B, 0x1C),
        (_, true) => t.bg_elevated,
        _ => Color32::TRANSPARENT,
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(4), fill);
    let ink = if matches!(kind, WinBtn::Close) && hover {
        Color32::WHITE
    } else {
        t.ink
    };
    let c = rect.center();
    let p = ui.painter();
    match kind {
        WinBtn::Minimize => {
            p.line_segment(
                [c + Vec2::new(-5.0, 0.0), c + Vec2::new(5.0, 0.0)],
                Stroke::new(1.5_f32, ink),
            );
        }
        WinBtn::Maximize => {
            let r = egui::Rect::from_center_size(c, Vec2::splat(10.0));
            p.rect_stroke(
                r,
                CornerRadius::ZERO,
                Stroke::new(1.5_f32, ink),
                egui::StrokeKind::Outside,
            );
        }
        WinBtn::Restore => {
            let back = egui::Rect::from_min_size(c + Vec2::new(-2.0, -5.0), Vec2::splat(9.0));
            let front = egui::Rect::from_min_size(c + Vec2::new(-5.0, -2.0), Vec2::splat(9.0));
            p.rect_stroke(
                back,
                CornerRadius::ZERO,
                Stroke::new(1.2_f32, ink),
                egui::StrokeKind::Outside,
            );
            p.rect_filled(front, CornerRadius::ZERO, t.bg_deep);
            p.rect_stroke(
                front,
                CornerRadius::ZERO,
                Stroke::new(1.2_f32, ink),
                egui::StrokeKind::Outside,
            );
        }
        WinBtn::Close => {
            let s = 5.0;
            p.line_segment(
                [c + Vec2::new(-s, -s), c + Vec2::new(s, s)],
                Stroke::new(1.5_f32, ink),
            );
            p.line_segment(
                [c + Vec2::new(s, -s), c + Vec2::new(-s, s)],
                Stroke::new(1.5_f32, ink),
            );
        }
    }
    response.on_hover_text(match kind {
        WinBtn::Minimize => "Minimize",
        WinBtn::Maximize => "Maximize",
        WinBtn::Restore => "Restore",
        WinBtn::Close => "Close",
    })
}

fn titlebar_sidebar_toggle_btn(ui: &mut Ui, t: &Tokens, expanded: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
    let hovered = response.hovered();
    if ui.is_rect_visible(rect) {
        if hovered {
            ui.painter().rect(
                rect,
                CornerRadius::same(7),
                NAV_ITEM_HOVER_FILL,
                Stroke::new(1.0_f32, NAV_ITEM_HOVER_BORDER),
                egui::StrokeKind::Inside,
            );
        }
        let color = if hovered { t.ink } else { NAV_ITEM_IDLE_INK };
        icons::paint_sidebar_toggle(ui.painter(), rect.center(), expanded, color);
    }
    let tip = if expanded {
        "Collapse sidebar (Ctrl+B)"
    } else {
        "Expand sidebar (Ctrl+B)"
    };
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
}

fn titlebar_settings_btn(ui: &mut Ui, t: &Tokens, active: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
    let hovered = response.hovered();
    if ui.is_rect_visible(rect) {
        let fill = if active || hovered {
            t.bg_elevated
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
        }
        let color = if active || hovered { t.ink } else { t.muted };
        icons::paint_settings_gear(ui.painter(), rect.center(), color);
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Settings (stub)")
}

fn draw_nav(ui: &mut Ui, t: &Tokens, nav: &mut NavId, collapsed: bool) {
    let item_w = ui.available_width();
    let item_h = 48.0_f32;

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 10.0;
        for &(id, label) in icons::NAV {
            let selected = *nav == id;
            let (rect, response) =
                ui.allocate_exact_size(Vec2::new(item_w, item_h), Sense::click());
            let hovered = response.hovered();
            if ui.is_rect_visible(rect) {
                if selected {
                    paint_gradient_rounded_pill(
                        ui.painter(),
                        rect,
                        10.0,
                        1.15,
                        NAV_ITEM_SELECTED_FILL_LEFT,
                        NAV_ITEM_SELECTED_FILL_RIGHT,
                        NAV_ITEM_SELECTED_BORDER_LEFT,
                        NAV_ITEM_SELECTED_BORDER_RIGHT,
                    );
                } else if hovered {
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(10),
                        NAV_ITEM_HOVER_FILL,
                        Stroke::new(1.0_f32, NAV_ITEM_HOVER_BORDER),
                        egui::StrokeKind::Inside,
                    );
                }
                let icon_color = if selected {
                    NAV_ITEM_SELECTED_ICON
                } else if hovered {
                    t.ink
                } else {
                    NAV_ITEM_IDLE_INK
                };
                if collapsed {
                    icons::paint_nav_icon(ui.painter(), rect.center(), id, icon_color);
                } else {
                    let icon_center = egui::pos2(rect.left() + 26.0, rect.center().y);
                    icons::paint_nav_icon(ui.painter(), icon_center, id, icon_color);
                    let text_color = if selected {
                        NAV_ITEM_SELECTED_TEXT
                    } else if hovered {
                        t.ink
                    } else {
                        NAV_ITEM_IDLE_INK
                    };
                    ui.painter().text(
                        egui::pos2(rect.left() + 52.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        label,
                        egui::FontId::proportional(15.0),
                        text_color,
                    );
                }
            }
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            if response.clicked() {
                *nav = id;
            }
            if collapsed {
                response.on_hover_text(label);
            }
        }
    });
}

fn lerp_rgb(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |u: u8, v: u8| -> u8 { (u as f32 + (v as f32 - u as f32) * t).round() as u8 };
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

fn rounded_rect_ring(rect: egui::Rect, radius: f32, corner_steps: usize) -> Vec<egui::Pos2> {
    let r = radius.clamp(0.0, (rect.width().min(rect.height())) * 0.5);
    let mut pts = Vec::with_capacity(corner_steps * 4);
    let corners = [
        (
            egui::pos2(rect.right() - r, rect.top() + r),
            -std::f32::consts::FRAC_PI_2,
            0.0_f32,
        ),
        (
            egui::pos2(rect.right() - r, rect.bottom() - r),
            0.0_f32,
            std::f32::consts::FRAC_PI_2,
        ),
        (
            egui::pos2(rect.left() + r, rect.bottom() - r),
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        ),
        (
            egui::pos2(rect.left() + r, rect.top() + r),
            std::f32::consts::PI,
            std::f32::consts::PI + std::f32::consts::FRAC_PI_2,
        ),
    ];
    for (center, start_a, end_a) in corners {
        for i in 0..corner_steps {
            let frac = i as f32 / (corner_steps - 1).max(1) as f32;
            let a = start_a + (end_a - start_a) * frac;
            pts.push(egui::pos2(center.x + r * a.cos(), center.y + r * a.sin()));
        }
    }
    pts
}

#[allow(clippy::too_many_arguments)]
fn build_gradient_rounded_pill_mesh(
    rect: egui::Rect,
    radius: f32,
    stroke_w: f32,
    fill_left: Color32,
    fill_right: Color32,
    border_left: Color32,
    border_right: Color32,
) -> egui::epaint::Mesh {
    use egui::epaint::{Mesh, Vertex, WHITE_UV};

    const CORNER_STEPS: usize = 12;
    const AA_FRINGE: f32 = 0.75;

    let mut mesh = Mesh::default();
    let w = rect.width().max(1.0);
    let t_of = |x: f32| ((x - rect.left()) / w).clamp(0.0, 1.0);
    let add_v = |mesh: &mut Mesh, pos: egui::Pos2, color: Color32| -> u32 {
        let idx = mesh.vertices.len() as u32;
        mesh.vertices.push(Vertex {
            pos,
            uv: WHITE_UV,
            color,
        });
        idx
    };

    let outer_pts = rounded_rect_ring(rect, radius, CORNER_STEPS);
    let inner_rect = rect.shrink(stroke_w);
    let inner_r = (radius - stroke_w).max(0.0);
    let inner_pts = rounded_rect_ring(inner_rect, inner_r, CORNER_STEPS);
    let aa_outer_pts = rounded_rect_ring(rect.expand(AA_FRINGE), radius + AA_FRINGE, CORNER_STEPS);
    let aa_inner_pts = rounded_rect_ring(
        inner_rect.shrink(AA_FRINGE * 0.7),
        (inner_r - AA_FRINGE * 0.7).max(0.0),
        CORNER_STEPS,
    );
    let n = outer_pts.len();

    // 1. Interior fill (exact horizontal linear gradient via center triangle fan).
    let center = rect.center();
    let c_idx = add_v(&mut mesh, center, lerp_rgb(fill_left, fill_right, t_of(center.x)));
    let fill_ring_base = mesh.vertices.len() as u32;
    for &p in &inner_pts {
        add_v(&mut mesh, p, lerp_rgb(fill_left, fill_right, t_of(p.x)));
    }
    for i in 0..n {
        let next = (i + 1) % n;
        mesh.indices.extend_from_slice(&[
            c_idx,
            fill_ring_base + i as u32,
            fill_ring_base + next as u32,
        ]);
    }

    // Helper to append a closed quad strip between two rings of length `n`.
    let push_strip = |mesh: &mut Mesh, base_a: u32, base_b: u32| {
        for i in 0..n {
            let next = (i + 1) % n;
            let a0 = base_a + i as u32;
            let a1 = base_a + next as u32;
            let b0 = base_b + i as u32;
            let b1 = base_b + next as u32;
            mesh.indices.extend_from_slice(&[a0, b0, b1, a0, b1, a1]);
        }
    };

    // 2. Crisp rounded border ring with left-to-right horizontal gradient.
    let border_outer_base = mesh.vertices.len() as u32;
    for &p in &outer_pts {
        add_v(&mut mesh, p, lerp_rgb(border_left, border_right, t_of(p.x)));
    }
    let border_inner_base = mesh.vertices.len() as u32;
    for &p in &inner_pts {
        add_v(&mut mesh, p, lerp_rgb(border_left, border_right, t_of(p.x)));
    }
    push_strip(&mut mesh, border_outer_base, border_inner_base);

    // 3. Outer & inner anti-aliasing feather strips for smooth rounded corners.
    let aa_outer_base = mesh.vertices.len() as u32;
    for &p in &aa_outer_pts {
        let c = lerp_rgb(border_left, border_right, t_of(p.x));
        add_v(&mut mesh, p, Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 0));
    }
    push_strip(&mut mesh, aa_outer_base, border_outer_base);

    let aa_inner_base = mesh.vertices.len() as u32;
    for &p in &aa_inner_pts {
        let c = lerp_rgb(border_left, border_right, t_of(p.x));
        add_v(&mut mesh, p, Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 0));
    }
    push_strip(&mut mesh, border_inner_base, aa_inner_base);

    mesh
}

#[allow(clippy::too_many_arguments)]
fn paint_gradient_rounded_pill(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: f32,
    stroke_w: f32,
    fill_left: Color32,
    fill_right: Color32,
    border_left: Color32,
    border_right: Color32,
) {
    let mesh = build_gradient_rounded_pill_mesh(
        rect,
        radius,
        stroke_w,
        fill_left,
        fill_right,
        border_left,
        border_right,
    );
    painter.add(egui::Shape::mesh(mesh));
}

fn draw_nav_stub(ui: &mut Ui, t: &Tokens, nav: NavId) {
    let title = match nav {
        NavId::Memory => "MEMORY (stub)",
        NavId::Facts => "FACTS (stub)",
        NavId::IrGraph => "SEMANTIC IR GRAPH",
        NavId::Agents => "AGENT CHAT",
        NavId::Console => "DEBUGGER CONSOLE",
    };
    ui.label(
        RichText::new(title)
            .strong()
            .color(t.ink)
            .size(13.0),
    );
    ui.add_space(12.0);
    ui.centered_and_justified(|ui| {
        ui.label(
            RichText::new("Pane lands in a later release (R4).")
                .color(t.muted)
                .size(14.0),
        );
    });
}

fn draw_agents_chat(
    ui: &mut Ui,
    t: &Tokens,
    chat: &ChatState,
    chat_slot: Arc<Mutex<ChatState>>,
) {
    // Header
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(
            RichText::new("AGENT CHAT")
                .strong()
                .color(t.ink)
                .size(13.0),
        );
        let (dot, label) = if !chat.reachable {
            (t.danger, "Offline")
        } else if chat.turn_busy() {
            (t.cyan, "Busy")
        } else if chat.has_chat_project() {
            (t.ok, "Ready")
        } else {
            (t.muted, "Idle")
        };
        icons::status_dot(ui, dot);
        ui.label(RichText::new(label).color(dot).size(12.0));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let provider = if chat.provider.is_empty() {
                "provider -".to_string()
            } else if chat.provider_ready {
                format!("{} ready", chat.provider)
            } else {
                format!("{} (key needed)", chat.provider)
            };
            ui.label(RichText::new(provider).color(t.muted).size(11.0));
            if !chat.session_id.is_empty() {
                ui.label(RichText::new("·").color(t.muted));
                ui.label(
                    RichText::new(&chat.session_id)
                        .color(t.muted)
                        .monospace()
                        .size(11.0),
                );
            }
        });
    });

    // Toolbar - matching outline buttons
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let btn_h = 30.0;
        let attach = egui::Button::new(RichText::new("Attach host").size(12.0).color(t.ink))
            .fill(t.bg_elevated)
            .stroke(Stroke::new(1.0_f32, t.purple.gamma_multiply(0.7)))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(112.0, btn_h));
        if ui
            .add_enabled(chat.reachable && !chat.turn_busy(), attach)
            .on_hover_text("POST /api/host/start")
            .clicked()
        {
            chat::attach(Arc::clone(&chat_slot));
        }

        let project = egui::Button::new(RichText::new("New chat project").size(12.0).color(t.ink))
            .fill(t.bg_elevated)
            .stroke(Stroke::new(1.0_f32, t.cyan.gamma_multiply(0.7)))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(136.0, btn_h));
        if ui
            .add_enabled(chat.reachable && !chat.turn_busy(), project)
            .on_hover_text("POST /api/project kind=chat")
            .clicked()
        {
            chat::ensure_chat_project(Arc::clone(&chat_slot));
        }

        if let Some(p) = &chat.project {
            framed_chip(
                ui,
                &format!("{} · {} · {}", p.name, p.kind, p.mount_status),
                t.border,
                t.bg_elevated,
                t.muted,
                None,
            );
        }
    });

    if let Some(err) = chat.action_error.as_ref().or(chat.last_error.as_ref()) {
        ui.add_space(6.0);
        Frame::NONE
            .fill(t.danger.gamma_multiply(0.12))
            .stroke(Stroke::new(1.0_f32, t.danger.gamma_multiply(0.45)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.label(RichText::new(err).color(t.danger).size(11.0));
            });
    }

    // Message log fills the central page; composer is docked in its own bottom panel.
    ui.add_space(8.0);
    let log_h = ui.available_height().max(1.0);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), log_h),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_min_height(log_h);
            ui.set_max_height(log_h);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .id_salt("agents_chat_log")
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if !chat.reachable {
                        chat_empty_hint(
                            ui,
                            t,
                            "Host unreachable - start surface (:7410) / host (:7420), then Attach.",
                        );
                    } else if chat.messages.is_empty() {
                        chat_empty_hint(
                            ui,
                            t,
                            if chat.has_chat_project() {
                                "No messages yet - ask the host to run a turn."
                            } else {
                                "Attach the host, create a chat project, then send a message."
                            },
                        );
                    }
                    for msg in &chat.messages {
                        ui.add_space(8.0);
                        chat_bubble(ui, t, &msg.role, &msg.text);
                    }
                });
        },
    );
}

fn draw_agents_composer(
    ui: &mut Ui,
    t: &Tokens,
    chat: &ChatState,
    draft: &mut String,
    chat_slot: Arc<Mutex<ChatState>>,
    request_focus: bool,
) {
    let can_send = chat.reachable && chat.has_chat_project() && !chat.turn_busy();
    let draft_id = ui.make_persistent_id(chat::COMPOSER_DRAFT_ID);
    if request_focus {
        ui.memory_mut(|m| m.request_focus(draft_id));
    }
    let draft_focused = ui.memory(|m| m.has_focus(draft_id));
    let mut send_on_enter = false;
    if draft_focused && can_send {
        ui.input_mut(|i| {
            i.events.retain(|e| match e {
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    modifiers,
                    ..
                } if !modifiers.shift => {
                    send_on_enter = true;
                    false
                }
                _ => true,
            });
        });
    }

    // Use less than available height so the panel's deep-bg margin below stays visible
    // (that gap is what keeps the bottom stroke/rounding from looking cut off).
    let h = (ui.available_height() - 2.0).max(72.0);
    let w = ui.available_width();
    ui.allocate_ui_with_layout(Vec2::new(w, h), Layout::top_down(Align::Min), |ui| {
        ui.set_min_size(Vec2::new(w, h));
        ui.set_max_size(Vec2::new(w, h));
        Frame::NONE
            .fill(t.bg_elevated)
            .stroke(Stroke::new(1.0_f32, t.purple.gamma_multiply(0.35)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                let inner_h = ui.available_height().max(36.0);
                ui.set_max_height(inner_h);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui.spacing_mut().item_spacing.y = 4.0;
                    let send_w = 88.0;
                    let edit_w = (ui.available_width() - send_w - 12.0).max(120.0);
                    let hint_h = 14.0_f32;
                    let edit_h = (ui.available_height() - hint_h - 4.0).max(24.0);
                    ui.vertical(|ui| {
                        let edit = egui::TextEdit::multiline(draft)
                            .id(draft_id)
                            .desired_width(edit_w)
                            .desired_rows(2)
                            .hint_text("Message the host agent...")
                            .font(egui::TextStyle::Body)
                            .frame(false);
                        ui.add_enabled_ui(can_send, |ui| {
                            ui.set_min_height(edit_h);
                            ui.set_max_height(edit_h);
                            ui.add(edit);
                        });
                        ui.label(
                            RichText::new("Enter to send / Shift+Enter for newline")
                                .color(t.muted)
                                .size(10.0),
                        );
                    });

                    ui.with_layout(Layout::top_down(Align::Center), |ui| {
                        ui.add_space((edit_h - 36.0).max(0.0) * 0.35);
                        let send = egui::Button::new(
                            RichText::new("Send").size(13.0).color(Color32::WHITE),
                        )
                        .fill(t.purple_deep)
                        .stroke(Stroke::new(1.0_f32, t.purple.gamma_multiply(0.85)))
                        .corner_radius(CornerRadius::same(6))
                        .min_size(Vec2::new(send_w, 36.0));
                        let send_clicked = ui
                            .add_enabled(can_send && !draft.trim().is_empty(), send)
                            .clicked();
                        if (send_clicked || send_on_enter) && can_send {
                            let text = draft.trim().to_string();
                            if !text.is_empty() {
                                draft.clear();
                                chat::send_message(Arc::clone(&chat_slot), text);
                            }
                        }
                    });
                });
            });
    });
}

fn chat_empty_hint(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(24.0);
        ui.label(RichText::new(text).color(t.muted).size(13.0));
    });
}

fn chat_bubble(ui: &mut Ui, t: &Tokens, role: &str, text: &str) {
    let (who, accent, fill, align_right, width_frac) = match role {
        "user" => (
            "You",
            t.cyan,
            Color32::from_rgba_unmultiplied(0x2E, 0xE6, 0xD6, 42),
            true,
            0.62,
        ),
        "system" => (
            "System",
            t.muted,
            Color32::from_rgb(0x16, 0x1A, 0x24),
            false,
            0.88,
        ),
        _ => (
            "Agent",
            t.purple,
            Color32::from_rgba_unmultiplied(0x7C, 0x5C, 0xFF, 48),
            false,
            0.62,
        ),
    };

    let max_w = (ui.available_width() * width_frac).max(200.0);
    ui.horizontal(|ui| {
        let avail = ui.available_width();
        let bubble_w = max_w.min(avail);
        if align_right {
            ui.add_space((avail - bubble_w).max(0.0));
        }
        ui.allocate_ui_with_layout(
            Vec2::new(bubble_w, 0.0),
            Layout::top_down(Align::Min),
            |ui| {
                Frame::NONE
                    .fill(fill)
                    .stroke(Stroke::new(1.25_f32, accent.gamma_multiply(0.65)))
                    .corner_radius(CornerRadius {
                        nw: if align_right { 12 } else { 4 },
                        ne: if align_right { 4 } else { 12 },
                        sw: 12,
                        se: 12,
                    })
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(bubble_w - 8.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            icons::status_dot(ui, accent);
                            ui.label(RichText::new(who).color(accent).strong().size(11.0));
                        });
                        ui.add_space(4.0);
                        ui.label(RichText::new(text).color(t.ink).size(13.0));
                    });
            },
        );
    });
}

fn draw_console(
    ui: &mut Ui,
    t: &Tokens,
    bus: &BusState,
    console_flash: &mut Option<ConsoleFlash>,
) {
    let flash_intensity = console_flash.as_ref().map(|f| f.intensity()).unwrap_or(0.0);
    if flash_intensity <= 0.0 {
        *console_flash = None;
    } else {
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }

    ui.horizontal(|ui| {
        ui.label(
            RichText::new("DEBUGGER CONSOLE")
                .strong()
                .color(t.ink)
                .size(13.0),
        );
        let (dot, label, label_color) = if bus.connected {
            (t.ok, "Live", t.ok)
        } else if bus.stub_note.as_deref().is_some_and(|n| n.starts_with("Host")) {
            (t.cyan, "Host", t.cyan)
        } else {
            (t.danger, "Offline", t.danger)
        };
        icons::status_dot(ui, dot);
        ui.label(RichText::new(label).color(label_color).size(12.0));
        if let Some(flash) = console_flash.as_ref() {
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!("Evidence: {} {}", flash.op_id, flash.tool))
                    .monospace()
                    .size(11.0)
                    .color(t.cyan),
            );
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(icons::glyph(icons::EXPAND, 16.0, t.muted));
            ui.add_space(6.0);
            ui.label(
                RichText::new("Agent: SemanticStepper")
                    .color(t.muted)
                    .size(12.0),
            );
        });
    });
    ui.add_space(6.0);

    let matched_idx = console_flash
        .as_ref()
        .and_then(|f| bus.logs.iter().rposition(|l| f.matches(l)));

    // Log flush on page bg - height is exact remaining so it cannot underlap footer.
    let log_h = ui.available_height().max(1.0);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), log_h),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_min_height(log_h);
            ui.set_max_height(log_h);
            ui.set_clip_rect(ui.max_rect());
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(matched_idx.is_none())
                .id_salt("debugger_log_lines")
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if bus.logs.is_empty() {
                        ui.label(
                            RichText::new("No events yet - waiting on surface WS")
                                .color(t.muted)
                                .monospace()
                                .size(12.0),
                        );
                    }
                    for (idx, line) in bus.logs.iter().enumerate() {
                        let is_flash = matched_idx == Some(idx) && flash_intensity > 0.0;
                        let tag_color = if line.tag == "[OK]" {
                            t.ok
                        } else {
                            t.cyan
                        };
                        let msg_color = match line.tone {
                            LogTone::Ink => t.ink,
                            LogTone::Muted => t.muted,
                            LogTone::Ok => t.ok,
                            LogTone::Danger => t.danger,
                            LogTone::Cyan => t.cyan,
                        };
                        let row_resp = Frame::NONE
                            .fill(if is_flash {
                                t.cyan.gamma_multiply(flash_intensity * 0.28)
                            } else {
                                Color32::TRANSPARENT
                            })
                            .inner_margin(egui::Margin::symmetric(4, 1))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.label(
                                        RichText::new(&line.ts)
                                            .color(t.muted)
                                            .monospace()
                                            .size(12.0),
                                    );
                                    ui.label(
                                        RichText::new(&line.tag)
                                            .color(tag_color)
                                            .monospace()
                                            .size(12.0),
                                    );
                                    ui.label(
                                        RichText::new(&line.message)
                                            .color(msg_color)
                                            .monospace()
                                            .size(12.0),
                                    );
                                });
                            })
                            .response;
                        if is_flash {
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(
                                    row_resp.rect.min,
                                    Vec2::new(2.0, row_resp.rect.height()),
                                ),
                                0.0,
                                t.cyan.gamma_multiply(flash_intensity),
                            );
                            if let Some(flash) = console_flash.as_mut() {
                                if !flash.scrolled {
                                    row_resp.scroll_to_me(Some(Align::Center));
                                    flash.scrolled = true;
                                }
                            }
                        }
                    }
                });
        },
    );
}

fn extract_latest_snapshot(review_feed: &Arc<Mutex<ReviewFeedState>>) -> Option<LatestSnapshotInfo> {
    let guard = review_feed.lock().ok()?;
    let snap = guard
        .projection
        .as_ref()?
        .snapshots
        .iter()
        .max_by_key(|s| s.created_at_unix_ms)?;
    let display_name = if snap.note.trim().is_empty() {
        snap.id.clone()
    } else {
        snap.note.trim().to_string()
    };
    Some(LatestSnapshotInfo {
        id: snap.id.clone(),
        display_name,
    })
}

fn extract_live_target_labels(ir_feed: &IrFeedState) -> Vec<String> {
    let Some(graph) = ir_feed.graph.as_ref() else {
        return Vec::new();
    };
    graph
        .nodes
        .iter()
        .filter(|n| {
            n.kind == "process"
                && n.props.get("live").and_then(|v| v.as_bool()) == Some(true)
                && !matches!(
                    n.props.get("state").and_then(|v| v.as_str()),
                    Some("reset" | "exited" | "dead" | "detached")
                )
        })
        .map(|n| {
            let pid = n
                .props
                .get("pid")
                .and_then(|v| v.as_i64())
                .map(|p| format!("pid {p}"))
                .unwrap_or_else(|| n.id.clone());
            let name = n
                .props
                .get("name")
                .or_else(|| n.props.get("program"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    n.props
                        .get("binary")
                        .and_then(|v| v.as_str())
                        .and_then(|b| b.rsplit('/').next())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(n.label.as_str());
            if name.is_empty() || name == pid {
                pid
            } else {
                format!("{pid} {name}")
            }
        })
        .collect()
}

fn badge(ui: &mut Ui, text: &str, border: Color32, fill: Color32) {
    Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(border).size(11.0).strong());
        });
}

fn framed_chip(
    ui: &mut Ui,
    text: &str,
    border: Color32,
    fill: Color32,
    ink: Color32,
    dot: Option<Color32>,
) {
    Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(c) = dot {
                    icons::status_dot(ui, c);
                }
                ui.label(RichText::new(text).color(ink).size(12.0));
            });
        });
}

fn display_status(h: &HostStatus) -> &str {
    if h.status.is_empty() {
        if h.ok {
            "ok"
        } else {
            "unknown"
        }
    } else {
        h.status.as_str()
    }
}

fn spawn_status_poller(
    slot: Arc<Mutex<StatusSnapshot>>,
    chat: Arc<Mutex<ChatState>>,
    host_up: Arc<Mutex<bool>>,
    run_store: Arc<Mutex<RunControlStore>>,
    egui_ctx: Option<egui::Context>,
) {
    std::thread::Builder::new()
        .name("petard-status-ping".into())
        .spawn(move || loop {
            let (next, raw) = ping_host();
            let up = next.error.is_none() && next.host.is_some();
            if let Ok(mut g) = host_up.lock() {
                *g = up;
            }
            if let Ok(mut g) = run_store.lock() {
                if let Some(value) = raw.as_ref() {
                    g.apply_status_value(value);
                } else {
                    g.mark_offline(
                        next.error
                            .as_deref()
                            .unwrap_or("unreachable (:7410 / :7420)"),
                    );
                }
            }
            if let Ok(mut g) = slot.lock() {
                *g = next;
            }
            if let Ok(mut g) = chat.lock() {
                if let Some(value) = raw {
                    chat::apply_status_json(&mut g, value);
                } else {
                    chat::mark_unreachable(&mut g);
                }
            }
            if let Some(ctx) = egui_ctx.as_ref() {
                ctx.request_repaint();
            }
            // Pull full transcript; status payload may omit older turns.
            chat::refresh_chat(&chat);
            std::thread::sleep(Duration::from_secs(2));
        })
        .ok();
}

fn ping_host() -> (StatusSnapshot, Option<serde_json::Value>) {
    let endpoints = [
        ("surface :7410", "http://127.0.0.1:7410/api/host/status"),
        ("host :7420", "http://127.0.0.1:7420/status"),
    ];
    for (source, url) in endpoints {
        match ureq::get(url).timeout(Duration::from_millis(800)).call() {
            Ok(resp) => match resp.into_json::<serde_json::Value>() {
                Ok(value) => match serde_json::from_value::<HostStatus>(value.clone()) {
                    Ok(host) => {
                        return (
                            StatusSnapshot {
                                source: source.into(),
                                host: Some(host),
                                error: None,
                            },
                            Some(value),
                        );
                    }
                    Err(e) => {
                        return (
                            StatusSnapshot {
                                source: source.into(),
                                host: None,
                                error: Some(format!("bad json: {e}")),
                            },
                            Some(value),
                        );
                    }
                },
                Err(e) => {
                    return (
                        StatusSnapshot {
                            source: source.into(),
                            host: None,
                            error: Some(format!("bad json: {e}")),
                        },
                        None,
                    );
                }
            },
            Err(_) => continue,
        }
    }
    (
        StatusSnapshot {
            source: String::new(),
            host: None,
            error: Some("unreachable (:7410 / :7420)".into()),
        },
        None,
    )
}

/// Copies legacy eframe storage (`%APPDATA%\Petard IDE`) into the renamed `Petard` storage dir
/// if `new_dir` does not yet have persisted state. Non-destructive: never overwrites existing
/// files in `new_dir` and leaves `old_dir` intact.
fn migrate_storage_dir(old_dir: &Path, new_dir: &Path) -> std::io::Result<bool> {
    if !old_dir.is_dir() {
        return Ok(false);
    }
    if new_dir.join("app.ron").is_file() {
        return Ok(false);
    }
    copy_dir_non_destructive(old_dir, new_dir)?;
    Ok(true)
}

fn copy_dir_non_destructive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_non_destructive(&src_path, &dst_path)?;
        } else if !dst_path.exists() {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Resolves the platform eframe storage directory for `app_id`, matching `eframe::storage_dir`:
/// - Windows: `%APPDATA%\<app_id>\data`
/// - macOS:   `~/Library/Application Support/<app_id-with-dashes>`
/// - Linux:   `$XDG_DATA_HOME/<appid>` or `~/.local/share/<appid>`
fn app_storage_dir(app_id: &str) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join(app_id).join("data"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join("Library")
                .join("Application Support")
                .join(app_id.replace(|c: char| c.is_ascii_whitespace(), "-"))
        })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })?;
        Some(
            base.join(
                app_id
                    .to_lowercase()
                    .replace(|c: char| c.is_ascii_whitespace(), ""),
            ),
        )
    }
}

fn migrate_legacy_storage() {
    if let (Some(old_dir), Some(new_dir)) =
        (app_storage_dir(LEGACY_APP_NAME), app_storage_dir(APP_NAME))
    {
        let _ = migrate_storage_dir(&old_dir, &new_dir);
    }
}

fn main() -> eframe::Result<()> {
    migrate_legacy_storage();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([760.0, 600.0])
            .with_title(APP_NAME)
            .with_decorations(false)
            .with_icon(brand::window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| Ok(Box::new(PetardApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nav_auto_collapses_below_threshold() {
        assert!(!is_nav_collapsed(None, 1280.0));
        assert!(!is_nav_collapsed(None, NAV_AUTO_COLLAPSE_WIDTH));
        assert!(is_nav_collapsed(None, NAV_AUTO_COLLAPSE_WIDTH - 1.0));
    }

    #[test]
    fn nav_manual_preference_overrides_auto() {
        assert!(is_nav_collapsed(Some(true), 1600.0));
        assert!(!is_nav_collapsed(Some(false), 960.0));
    }

    #[test]
    fn nav_items_match_expected_labels() {
        let labels: Vec<&str> = icons::NAV.iter().map(|&(_, label)| label).collect();
        assert_eq!(
            labels,
            vec!["IR Graph", "Memory", "Facts", "Agents", "Console"]
        );
    }

    #[test]
    fn sidebar_renders_expanded_and_collapsed_without_settings_in_rail() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        theme::apply(&ctx, &t);

        for (collapsed, w) in [(false, NAV_WIDTH_EXPANDED), (true, NAV_WIDTH_COLLAPSED)] {
            let mut nav = NavId::IrGraph;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1280.0, 800.0),
                )),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::SidePanel::left("nav_test")
                    .exact_width(w)
                    .resizable(false)
                    .frame(
                        Frame::NONE
                            .fill(NAV_RAIL_BG)
                            .inner_margin(egui::Margin::symmetric(10, 12)),
                    )
                    .show(ctx, |ui| {
                        draw_nav(ui, &t, &mut nav, collapsed);
                    });
            });
            assert!(!out.shapes.is_empty());
        }
    }

    #[test]
    fn ctrl_b_toggles_sidebar_and_is_suppressed_while_typing() {
        let ctx = egui::Context::default();
        let mut pref: Option<bool> = None;

        let ctrl_b_input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1280.0, 800.0),
            )),
            modifiers: egui::Modifiers::COMMAND,
            events: vec![egui::Event::Key {
                key: egui::Key::B,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..Default::default()
        };

        // Outside any text input: Ctrl+B collapses the expanded sidebar.
        let mut fired = false;
        let _ = ctx.run(ctrl_b_input(), |ctx| {
            fired = handle_sidebar_shortcut(ctx, false, &mut pref);
        });
        assert!(fired);
        assert_eq!(pref, Some(true));

        // While a TextEdit has keyboard focus: Ctrl+B must be suppressed.
        let mut draft = String::new();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.text_edit_singleline(&mut draft);
                    resp.request_focus();
                });
            },
        );
        let mut fired_while_typing = true;
        let _ = ctx.run(ctrl_b_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ui.text_edit_singleline(&mut draft);
            });
            fired_while_typing = handle_sidebar_shortcut(ctx, true, &mut pref);
        });
        assert!(!fired_while_typing);
        assert_eq!(pref, Some(true));
    }

    #[test]
    fn selected_nav_pill_mesh_interpolates_left_to_right_gradient() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 12.0), Vec2::new(160.0, 48.0));
        let mesh = build_gradient_rounded_pill_mesh(
            rect,
            10.0,
            1.15,
            NAV_ITEM_SELECTED_FILL_LEFT,
            NAV_ITEM_SELECTED_FILL_RIGHT,
            NAV_ITEM_SELECTED_BORDER_LEFT,
            NAV_ITEM_SELECTED_BORDER_RIGHT,
        );
        assert!(!mesh.vertices.is_empty());
        assert!(!mesh.indices.is_empty());
        assert_eq!(mesh.indices.len() % 3, 0);

        // Opaque border vertices on the far left must be brighter purple than far right.
        let left_border = mesh
            .vertices
            .iter()
            .filter(|v| v.color.a() == 255 && (v.pos.x - rect.left()).abs() < 0.2)
            .map(|v| v.color)
            .next()
            .expect("left border vertex");
        let right_border = mesh
            .vertices
            .iter()
            .filter(|v| v.color.a() == 255 && (v.pos.x - rect.right()).abs() < 0.2)
            .map(|v| v.color)
            .next()
            .expect("right border vertex");
        assert_eq!(left_border, NAV_ITEM_SELECTED_BORDER_LEFT);
        assert_eq!(right_border, NAV_ITEM_SELECTED_BORDER_RIGHT);
        assert!(left_border.b() > right_border.b());
    }

    #[test]
    fn app_name_is_petard_not_petard_ide() {
        assert_eq!(APP_NAME, "Petard");
        assert!(!APP_NAME.contains("IDE"));
        assert_eq!(LEGACY_APP_NAME, "Petard IDE");
    }

    #[test]
    fn windows_subsystem_attribute_hides_console_outside_tests() {
        let src = include_str!("main.rs");
        assert!(
            src.contains(
                r#"#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]"#
            ),
            "main.rs must suppress the Windows console window in non-test builds"
        );
    }

    #[test]
    fn extract_live_target_labels_skips_reset_and_exited_processes() {
        let graph: ir_graph::feed::IrGraphDto = serde_json::from_value(serde_json::json!({
            "version": 1,
            "nodes": [
                {
                    "id": "process:60",
                    "kind": "process",
                    "label": "process:60",
                    "props": { "pid": 60, "binary": "/usr/local/bin/hello", "state": "reset", "live": false }
                },
                {
                    "id": "process:63",
                    "kind": "process",
                    "label": "process:63",
                    "props": { "pid": 63, "binary": "/usr/local/bin/hello", "state": "exited", "live": true }
                },
                {
                    "id": "process:70",
                    "kind": "process",
                    "label": "process:70",
                    "props": { "pid": 70, "binary": "/usr/local/bin/hello", "state": "stopped", "live": true }
                }
            ],
            "edges": []
        }))
        .expect("parse graph");
        let feed = IrFeedState {
            graph: Some(graph),
            ..Default::default()
        };
        assert_eq!(extract_live_target_labels(&feed), vec!["pid 70 hello"]);
    }

    #[test]
    fn legacy_storage_migration_copies_once_and_never_overwrites_existing() {
        let base = std::env::temp_dir().join(format!(
            "petard-storage-migration-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let old_dir = base.join("Petard IDE");
        let new_dir = base.join("Petard");

        // Missing old dir is a clean no-op.
        assert!(!migrate_storage_dir(&old_dir, &new_dir).expect("noop"));
        assert!(!new_dir.exists());

        // Populate legacy storage and migrate.
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("app.ron"), "mode: expanded").unwrap();
        assert!(migrate_storage_dir(&old_dir, &new_dir).expect("migrate"));
        assert_eq!(
            std::fs::read_to_string(new_dir.join("app.ron")).unwrap(),
            "mode: expanded"
        );

        // Once new storage exists, later runs never overwrite user's updated settings.
        std::fs::write(new_dir.join("app.ron"), "mode: docked").unwrap();
        assert!(!migrate_storage_dir(&old_dir, &new_dir).expect("skip existing"));
        assert_eq!(
            std::fs::read_to_string(new_dir.join("app.ron")).unwrap(),
            "mode: docked"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
