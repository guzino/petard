// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Centered flat dark-neon Settings modal (`egui::Modal`) with six categories:
//! Connection, Run, Display, Layout, Shortcuts, and About.
//!
//! Every setting carries an honest source tag (`Local`, `Host`, or `Read-only`).
//! Local settings apply live and debounce-save to `settings.json` (and flush on close);
//! network-affecting URL edits are staged until explicit `Test` / `Apply and reconnect`.

use crate::bus::BusState;
use crate::endpoints;
use crate::icons;
use crate::ir_graph::IrFeedState;
use crate::settings::{
    self, ConnectionSettings, DisplaySettings, KeyPost, LayoutSettings, ModelPublicView,
    ModelSettings, PopupKeys, RunSettings, SettingsStore, StartPage, StopBehavior, UiSettings,
    CODE_FONT_MAX, CODE_FONT_MIN, MODEL_PROVIDERS, MODEL_ROUNDS_MAX, UI_SCALE_MAX, UI_SCALE_MIN,
};
use crate::shell::{self, DropdownOption, SegmentOption, TextInputOptions};
use crate::shortcuts::{ShortcutScope, SHORTCUTS};
use crate::theme::Tokens;
use crate::transport::{self, RunControlStore, StepMode};
use crate::{StatusSnapshot, APP_NAME};
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Frame, Id, Layout, Margin, Modal, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsCategory {
    Connection,
    Run,
    Display,
    Layout,
    Projects,
    Shortcuts,
    About,
}

impl SettingsCategory {
    const ALL: &'static [(SettingsCategory, &'static str, &'static str)] = &[
        (SettingsCategory::Connection, icons::LAN, "Connection"),
        (SettingsCategory::Run, icons::TUNE, "Run"),
        (SettingsCategory::Display, icons::PALETTE, "Display"),
        (SettingsCategory::Layout, icons::VIEW_SIDEBAR, "Layout"),
        (SettingsCategory::Projects, icons::FOLDER, "Projects"),
        (SettingsCategory::Shortcuts, icons::KEYBOARD, "Shortcuts"),
        (SettingsCategory::About, icons::INFO, "About"),
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceTag {
    Local,
    Host,
    ReadOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestOutcome {
    Ok(String),
    Err(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HostOpState {
    #[default]
    Idle,
    Applying,
    Applied,
    Error(String),
}

/// Testable state machine for the Host `Step mode` row: posts once per change with a fresh
/// `request_id`, shows `Applying...` / `Applied` / error, and reverts to the host's value on 4xx.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct HostModeController {
    pub displayed_mode: StepMode,
    pub op: HostOpState,
    pub last_request_id: Option<String>,
}

#[allow(dead_code)]
impl HostModeController {
    pub fn sync_from_host(&mut self, host_mode: StepMode) {
        if self.op != HostOpState::Applying {
            self.displayed_mode = host_mode;
        }
    }

    /// Dispatches a mode change using `poster(payload) -> Result<(status_code, body), String>`.
    /// Returns `true` if a request was sent; no-ops if `next == self.displayed_mode`.
    pub fn select_mode_with<F>(
        &mut self,
        next: StepMode,
        host_fallback: StepMode,
        request_id: String,
        mut poster: F,
    ) -> bool
    where
        F: FnMut(Value) -> Result<(u16, Value), String>,
    {
        if next == self.displayed_mode && self.op != HostOpState::Applying {
            return false;
        }
        self.displayed_mode = next;
        self.op = HostOpState::Applying;
        self.last_request_id = Some(request_id.clone());

        let body = json!({
            "mode": next.wire_name(),
            "request_id": request_id,
        });
        match poster(body) {
            Ok((code, _val)) if (200..300).contains(&code) => {
                self.op = HostOpState::Applied;
            }
            Ok((code, val)) => {
                let err = val
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("request rejected");
                self.displayed_mode = host_fallback;
                self.op = HostOpState::Error(format!("HTTP {code}: {err}"));
            }
            Err(e) => {
                self.displayed_mode = host_fallback;
                self.op = HostOpState::Error(e);
            }
        }
        true
    }
}

pub struct SettingsModalState {
    pub open: bool,
    pub category: SettingsCategory,
    pub staged_surface_url: String,
    pub staged_host_url: String,
    pub test_in_flight: Arc<AtomicBool>,
    pub test_result: Arc<Mutex<Option<TestOutcome>>>,
    pub mode_op: Arc<Mutex<HostOpState>>,
    pub default_mode_op: Arc<Mutex<HostOpState>>,
    pub fix_loop_op: Arc<Mutex<HostOpState>>,
    pub confirm_reset_all: bool,
    pub copied_notice_until: Option<Instant>,
    pub staged_provider: String,
    pub staged_model: String,
    pub staged_fast: String,
    pub staged_base: String,
    pub staged_rounds: u32,
    /// Unsent key text. Cleared on Save, Clear, a provider change, and when the modal closes.
    /// Never written to settings.
    pub key_draft: String,
    /// Keys already saved in this window, one per provider. Not settings.json and not an OS store.
    pub provider_keys: Arc<Mutex<PopupKeys>>,
    /// Unsent GitHub read token text (#979). Wiped on Save and when the modal opens or
    /// closes. Never written to settings.
    pub read_token_draft: String,
    /// The GitHub read token, shared with the status poller that sends it again after a
    /// host restart.
    pub read_token: crate::github_session::SharedReadToken,
    pub model_in_flight: Arc<AtomicBool>,
    pub model_result: Arc<Mutex<Option<TestOutcome>>>,
    pub model_live: Arc<Mutex<Option<ModelPublicView>>>,
    model_fetch_started: Arc<AtomicBool>,
}

impl Default for SettingsModalState {
    fn default() -> Self {
        Self {
            open: false,
            category: SettingsCategory::Connection,
            staged_surface_url: endpoints::DEFAULT_SURFACE.into(),
            staged_host_url: endpoints::DEFAULT_HOST.into(),
            test_in_flight: Arc::new(AtomicBool::new(false)),
            test_result: Arc::new(Mutex::new(None)),
            mode_op: Arc::new(Mutex::new(HostOpState::Idle)),
            default_mode_op: Arc::new(Mutex::new(HostOpState::Idle)),
            fix_loop_op: Arc::new(Mutex::new(HostOpState::Idle)),
            confirm_reset_all: false,
            copied_notice_until: None,
            staged_provider: "stub".into(),
            staged_model: String::new(),
            staged_fast: String::new(),
            staged_base: String::new(),
            staged_rounds: 8,
            key_draft: String::new(),
            provider_keys: Arc::new(Mutex::new(PopupKeys::default())),
            read_token_draft: String::new(),
            read_token: Arc::default(),
            model_in_flight: Arc::new(AtomicBool::new(false)),
            model_result: Arc::new(Mutex::new(None)),
            model_live: Arc::new(Mutex::new(None)),
            model_fetch_started: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl SettingsModalState {
    /// Default state sharing `keys` with the host status poller, which re-sends the
    /// saved provider's key after a host restart.
    pub fn with_provider_keys(keys: Arc<Mutex<PopupKeys>>) -> Self {
        Self {
            provider_keys: keys,
            ..Self::default()
        }
    }

    /// Shares `read_token` (the GitHub read token, #979) with the status poller.
    pub fn with_read_token(mut self, read_token: crate::github_session::SharedReadToken) -> Self {
        self.read_token = read_token;
        self
    }

    pub fn open_to(&mut self, category: SettingsCategory, current: &UiSettings) {
        self.category = category;
        self.open_preserving_category(current);
    }

    pub fn open_preserving_category(&mut self, current: &UiSettings) {
        if !self.open {
            self.staged_surface_url = current.connection.surface_url.clone();
            self.staged_host_url = current.connection.host_url.clone();
            self.stage_model(&current.model);
            self.key_draft.clear();
            wipe(&mut self.read_token_draft);
            if let Ok(mut g) = self.test_result.lock() {
                *g = None;
            }
            if let Ok(mut g) = self.model_result.lock() {
                *g = None;
            }
            self.model_fetch_started.store(false, Ordering::Release);
            self.confirm_reset_all = false;
        }
        self.open = true;
    }

    pub fn close(&mut self, store: &mut SettingsStore) {
        if self.open {
            self.open = false;
            self.confirm_reset_all = false;
            self.key_draft.clear();
            wipe(&mut self.read_token_draft);
            self.model_fetch_started.store(false, Ordering::Release);
            store.flush();
        }
    }

    fn stage_model(&mut self, model: &ModelSettings) {
        self.staged_provider = model.provider.clone();
        self.staged_model = model.model.clone();
        self.staged_fast = model.fast_model.clone();
        self.staged_base = model.base_url.clone();
        self.staged_rounds = model.max_rounds;
    }
}

#[derive(Debug, Default)]
pub struct SettingsModalEffect {
    pub settings_changed: bool,
    pub sidebar_changed: Option<Option<bool>>,
    pub show_past_processes_changed: Option<bool>,
    pub toast: Option<String>,
    #[cfg(test)]
    pub modal_rect: Option<egui::Rect>,
    #[cfg(test)]
    pub rail_rect: Option<egui::Rect>,
    #[cfg(test)]
    pub content_rect: Option<egui::Rect>,
}

pub struct ModalContext<'a> {
    pub t: &'a Tokens,
    pub snap: &'a StatusSnapshot,
    pub ir_feed: &'a IrFeedState,
    pub bus: &'a BusState,
    pub run_store: &'a Arc<Mutex<RunControlStore>>,
    pub store: &'a mut SettingsStore,
}

/// Builds the plain-text diagnostics JSON copied by About > Copy diagnostics and the titlebar
/// context menu. Never includes tokens or chat transcripts.
pub fn build_diagnostics_json(
    snap: &StatusSnapshot,
    ir_feed: &IrFeedState,
    bus: &BusState,
    settings: &UiSettings,
) -> Value {
    let backend = ir_feed
        .graph
        .as_ref()
        .map(|g| g.sandbox_backend.as_str())
        .filter(|b| !b.is_empty())
        .or(snap.health_sandbox_backend.as_deref());
    let host_version = snap
        .host
        .as_ref()
        .map(|h| h.version.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("unknown (stack predates version field)");
    let control_version = snap
        .health_version
        .as_deref()
        .filter(|v| !v.is_empty())
        .unwrap_or("unknown (stack predates version field)");
    json!({
        "app": APP_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "git_sha": env!("PETARD_GIT_SHA"),
        "build_profile": env!("PETARD_BUILD_PROFILE"),
        "target": env!("PETARD_TARGET"),
        "source": snap.source,
        "surface": endpoints::current().surface_base(),
        "surface_latency_ms": snap.surface_latency_ms,
        "health_host_guard": snap.health_host_guard,
        "control_version": control_version,
        "host_version": host_version,
        "host_session_id": snap.host.as_ref().map(|h| h.session_id.as_str()),
        "host_provider": snap.host.as_ref().map(|h| h.provider.as_str()),
        "host_model": snap.host.as_ref().map(|h| h.model.as_str()),
        "ws_connected": bus.connected,
        "sandbox_backend": backend,
        "settings": settings,
        "memory": crate::memory::diag::latest_json(),
        "chat": crate::chat::diag::latest_json(),
    })
}

/// Renders the centered Settings `egui::Modal` when `state.open` is true.
pub fn show_modal(
    ctx: &egui::Context,
    state: &mut SettingsModalState,
    mctx: &mut ModalContext<'_>,
) -> SettingsModalEffect {
    let mut effect = SettingsModalEffect::default();
    if !state.open {
        return effect;
    }

    let screen = ctx.screen_rect();
    let modal_w = (screen.width() - 32.0).clamp(360.0, 720.0);
    let modal_h = (screen.height() - 64.0).clamp(320.0, 560.0);
    let compact_rail = modal_w < 640.0;
    let rail_w = if compact_rail { 48.0 } else { 172.0 };

    let t = mctx.t;
    let modal_frame = shell::modal_shell_frame();

    let mut close_requested = false;
    #[cfg(test)]
    let mut measured_rail_rect: Option<egui::Rect> = None;
    #[cfg(test)]
    let mut measured_content_rect: Option<egui::Rect> = None;

    let modal_resp = Modal::new(Id::new("settings_modal"))
        .backdrop_color(shell::MODAL_BACKDROP)
        .frame(modal_frame)
        .show(ctx, |ui| {
            ui.set_min_size(Vec2::new(modal_w, modal_h));
            ui.set_max_size(Vec2::new(modal_w, modal_h));
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                ui.set_width(modal_w);

                // 1. The shared 44 pt dialog header. Settings is the one fixed dialog: no drag.
                if shell::modal_header(
                    ui,
                    t,
                    Id::new("settings_modal"),
                    "Settings",
                    modal_w,
                    true,
                    false,
                )
                .close_clicked
                {
                    close_requested = true;
                }

                // 2. Body: transparent category rail on the obsidian-silk shell + recessed matte
                // `#09090C` content island separated by negative space (no 1 px dividers).
                // Both panes explicitly establish `Layout::top_down(Align::Min)` so child
                // widgets never inherit `horizontal_top`'s horizontal flow.
                let body_h = (modal_h - 44.0).max(200.0);
                let island_bezel = shell::SHELL_GUTTER_X;
                let content_outer_w = (modal_w - rail_w).max(200.0);
                let content_island_w = (content_outer_w - island_bezel).max(180.0);
                let content_island_h = (body_h - island_bezel).max(160.0);

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;

                    // Left category rail (transparent on `#131419` shell, borderless selection pill).
                    let rail_resp = ui.allocate_ui_with_layout(
                        Vec2::new(rail_w, body_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            Frame::NONE
                                .fill(Color32::TRANSPARENT)
                                .inner_margin(Margin {
                                    left: 8,
                                    right: 8,
                                    top: 2,
                                    bottom: 8,
                                })
                                .show(ui, |ui| {
                                    ui.set_min_size(Vec2::new(rail_w - 16.0, body_h - 10.0));
                                    ui.set_max_size(Vec2::new(rail_w - 16.0, body_h - 10.0));
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    let item_w = rail_w - 16.0;
                                    for &(cat, icon, label) in SettingsCategory::ALL {
                                        let selected = state.category == cat;
                                        let (rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(item_w, 34.0),
                                            Sense::click(),
                                        );
                                        let hovered = resp.hovered();
                                        if ui.is_rect_visible(rect) {
                                            let fill = if selected {
                                                shell::CONTROL_SELECTED_BG
                                            } else if hovered {
                                                shell::CONTROL_HOVER_BG
                                            } else {
                                                Color32::TRANSPARENT
                                            };
                                            let stroke = if resp.has_focus() {
                                                Stroke::new(1.0_f32, t.purple.gamma_multiply(0.85))
                                            } else {
                                                Stroke::NONE
                                            };
                                            ui.painter().rect(
                                                rect,
                                                CornerRadius::same(shell::ISLAND_RADIUS),
                                                fill,
                                                stroke,
                                                StrokeKind::Inside,
                                            );
                                            let col =
                                                if selected || hovered { t.ink } else { t.muted };
                                            let icon_col = if selected { t.purple } else { col };
                                            if compact_rail {
                                                ui.painter().text(
                                                    rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    icon,
                                                    egui::FontId::proportional(17.0),
                                                    icon_col,
                                                );
                                            } else {
                                                ui.painter().text(
                                                    egui::pos2(rect.left() + 18.0, rect.center().y),
                                                    egui::Align2::CENTER_CENTER,
                                                    icon,
                                                    egui::FontId::proportional(16.0),
                                                    icon_col,
                                                );
                                                ui.painter().text(
                                                    egui::pos2(rect.left() + 36.0, rect.center().y),
                                                    egui::Align2::LEFT_CENTER,
                                                    label,
                                                    egui::FontId::proportional(13.0),
                                                    col,
                                                );
                                            }
                                        }
                                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                                        if resp.clicked() {
                                            state.category = cat;
                                        }
                                        if compact_rail {
                                            resp.on_hover_text(label);
                                        }
                                    }
                                });
                        },
                    );
                    #[cfg(test)]
                    {
                        measured_rail_rect = Some(rail_resp.response.rect);
                    }
                    let _ = rail_resp;

                    // Right recessed matte `#09090C` content island (explicit vertical layout).
                    let content_resp = ui.allocate_ui_with_layout(
                        Vec2::new(content_outer_w, body_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            Frame::NONE
                                .inner_margin(Margin {
                                    left: 0,
                                    right: island_bezel as i8,
                                    top: 0,
                                    bottom: island_bezel as i8,
                                })
                                .show(ui, |ui| {
                                    shell::island_frame(t, Margin::symmetric(18, 14)).show(
                                        ui,
                                        |ui| {
                                            let inner_w = (content_island_w - 36.0).max(140.0);
                                            let inner_h = (content_island_h - 28.0).max(120.0);
                                            ui.set_min_size(Vec2::new(inner_w, inner_h));
                                            ui.set_max_size(Vec2::new(inner_w, inner_h));
                                            ScrollArea::vertical()
                                                .id_salt("settings_content_scroll")
                                                .max_width(inner_w)
                                                .max_height(inner_h)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    // Leave room for the floating/overlay scrollbar
                                                    // so right-aligned controls never clip.
                                                    let page_w = (inner_w - 10.0).max(120.0);
                                                    ui.vertical(|ui| {
                                                        ui.set_width(page_w);
                                                        ui.set_max_width(page_w);
                                                        ui.style_mut().wrap_mode =
                                                            Some(egui::TextWrapMode::Wrap);
                                                        ui.spacing_mut().item_spacing =
                                                            Vec2::new(8.0, 14.0);
                                                        match state.category {
                                                            SettingsCategory::Connection => {
                                                                draw_connection_page(
                                                                    ui,
                                                                    state,
                                                                    mctx,
                                                                    &mut effect,
                                                                );
                                                            }
                                                            SettingsCategory::Run => {
                                                                draw_run_page(
                                                                    ui,
                                                                    state,
                                                                    mctx,
                                                                    &mut effect,
                                                                );
                                                            }
                                                            SettingsCategory::Display => {
                                                                draw_display_page(
                                                                    ui,
                                                                    mctx,
                                                                    &mut effect,
                                                                );
                                                            }
                                                            SettingsCategory::Layout => {
                                                                draw_layout_page(
                                                                    ui,
                                                                    mctx,
                                                                    &mut effect,
                                                                );
                                                            }
                                                            SettingsCategory::Projects => {
                                                                draw_projects_page(
                                                                    ui,
                                                                    mctx,
                                                                    &mut effect,
                                                                );
                                                            }
                                                            SettingsCategory::Shortcuts => {
                                                                draw_shortcuts_page(ui, mctx.t);
                                                            }
                                                            SettingsCategory::About => {
                                                                draw_about_page(
                                                                    ui,
                                                                    state,
                                                                    mctx,
                                                                    &mut effect,
                                                                );
                                                            }
                                                        }
                                                    });
                                                });
                                        },
                                    );
                                });
                        },
                    );
                    #[cfg(test)]
                    {
                        measured_content_rect = Some(content_resp.response.rect);
                    }
                    let _ = content_resp;
                });
            });
        });

    #[cfg(test)]
    {
        effect.modal_rect = Some(modal_resp.response.rect);
        effect.rail_rect = measured_rail_rect;
        effect.content_rect = measured_content_rect;
    }

    if close_requested || modal_resp.should_close() {
        state.close(mctx.store);
    }

    effect
}

/// One unbreakable chip: a wrapping row moves it to the next line whole instead of squeezing
/// it into a column of single letters.
fn source_tag(ui: &mut Ui, t: &Tokens, tag: SourceTag) {
    let (text, color, bg) = match tag {
        SourceTag::Local => (
            RichText::new("Local").color(t.muted),
            t.muted,
            Some(shell::CONTROL_BG),
        ),
        SourceTag::Host => (
            RichText::new("Host").color(t.cyan),
            t.cyan,
            Some(t.cyan.gamma_multiply(0.12)),
        ),
        SourceTag::ReadOnly => (
            RichText::new("Read-only").italics().color(t.muted),
            t.muted,
            None,
        ),
    };
    let galley = egui::WidgetText::from(text.size(10.5)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    let pad = if bg.is_some() {
        Vec2::new(6.0, 1.5)
    } else {
        Vec2::ZERO
    };
    let (rect, _) = ui.allocate_exact_size(galley.size() + 2.0 * pad, Sense::hover());
    if let Some(fill) = bg {
        ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
    }
    ui.painter().galley(rect.min + pad, galley, color);
}

/// Below this text-column width the control moves under the text instead of beside it.
const SETTING_TEXT_MIN_W: f32 = 180.0;

fn setting_row(
    ui: &mut Ui,
    t: &Tokens,
    label: &str,
    tag: SourceTag,
    description: &str,
    control: impl FnOnce(&mut Ui),
) {
    const GAP: f32 = 14.0;
    let total_w = ui.available_width().max(1.0);
    let control_w = 232.0_f32.min(total_w * 0.48);
    let side_by_side = total_w - control_w - GAP >= SETTING_TEXT_MIN_W;
    let text_w = if side_by_side {
        total_w - control_w - GAP
    } else {
        total_w
    };
    let text = |ui: &mut Ui| {
        ui.allocate_ui_with_layout(Vec2::new(text_w, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(text_w);
            ui.set_max_width(text_w);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new(label).size(13.0).color(t.ink));
                source_tag(ui, t, tag);
            });
            if !description.is_empty() {
                ui.label(RichText::new(description).size(12.0).color(t.muted));
            }
        });
    };
    let control = |ui: &mut Ui| {
        let w = if side_by_side {
            control_w
        } else {
            total_w.min(280.0)
        };
        ui.allocate_ui_with_layout(Vec2::new(w, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(w);
            ui.set_max_width(w);
            control(ui);
        });
    };
    if side_by_side {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            text(ui);
            ui.add_space(GAP);
            control(ui);
        });
    } else {
        text(ui);
        ui.add_space(6.0);
        control(ui);
    }
    // Negative-space separation between setting rows (no 1 px hairline dividers).
    ui.add_space(4.0);
}

fn draw_connection_page(
    ui: &mut Ui,
    state: &mut SettingsModalState,
    mctx: &mut ModalContext<'_>,
    effect: &mut SettingsModalEffect,
) {
    let t = mctx.t;
    let prefs = mctx.store.get();

    // Surface URL (staged + Test + Apply and reconnect).
    let validation = endpoints::validate(&state.staged_surface_url);
    setting_row(
        ui,
        t,
        "Surface URL",
        SourceTag::Local,
        "Control surface HTTP/WS base. Staged until you click Apply and reconnect.",
        |ui| {
            let edit_w = (ui.available_width() - 2.0).clamp(120.0, 260.0);
            shell::themed_text_input(
                ui,
                t,
                "settings_surface_url",
                &mut state.staged_surface_url,
                TextInputOptions::new(endpoints::DEFAULT_SURFACE, edit_w),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                let testing = state.test_in_flight.load(Ordering::Acquire);
                let valid_ok = validation.is_ok();
                if shell::themed_secondary_button(ui, t, "Test", valid_ok && !testing).clicked() {
                    if let Ok(v) = &validation {
                        spawn_test_surface(
                            v.base.clone(),
                            Arc::clone(&state.test_in_flight),
                            Arc::clone(&state.test_result),
                            ui.ctx().clone(),
                        );
                    }
                }
                let changed = validation
                    .as_ref()
                    .map(|v| v.base != prefs.connection.surface_url)
                    .unwrap_or(false);
                if shell::themed_primary_button(ui, t, "Apply and reconnect", valid_ok && changed)
                    .clicked()
                {
                    if let Ok(v) = &validation {
                        let next_url = v.base.clone();
                        mctx.store.update(|s| s.connection.surface_url = next_url);
                        mctx.store.flush();
                        endpoints::configure(mctx.store.get().connection.endpoints());
                        endpoints::bump();
                        effect.settings_changed = true;
                    }
                }
            });
            match &validation {
                Err(msg) => {
                    ui.label(RichText::new(msg).size(11.5).color(t.danger));
                }
                Ok(v) if !v.loopback => {
                    ui.label(
                        RichText::new(
                            "The control surface has no authentication outside host-token routes. Only connect to machines you trust.",
                        )
                        .size(11.5)
                        .color(t.amber),
                    );
                }
                Ok(_) => {}
            }
            if state.test_in_flight.load(Ordering::Acquire) {
                ui.label(
                    RichText::new("Testing /health...")
                        .size(11.5)
                        .color(t.muted),
                );
            } else if let Ok(g) = state.test_result.lock() {
                match g.as_ref() {
                    Some(TestOutcome::Ok(msg)) => {
                        ui.label(RichText::new(msg).size(11.5).color(t.ok));
                    }
                    Some(TestOutcome::Err(msg)) => {
                        ui.label(RichText::new(msg).size(11.5).color(t.danger));
                    }
                    None => {}
                }
            }
        },
    );

    // Direct host fallback toggle + host URL when enabled.
    let mut fallback = prefs.connection.direct_host_fallback;
    setting_row(
        ui,
        t,
        "Direct host fallback",
        SourceTag::Local,
        "Off by default. When enabled, falls back to direct petard-host HTTP if the surface is unreachable.",
        |ui| {
            if shell::themed_toggle(
                ui,
                t,
                "settings_direct_host_fallback",
                &mut fallback,
                "Enable :7420 fallback",
            )
            .changed()
            {
                mctx.store
                    .update(|s| s.connection.direct_host_fallback = fallback);
                endpoints::configure(mctx.store.get().connection.endpoints());
                effect.settings_changed = true;
            }
            if fallback {
                ui.add_space(6.0);
                let host_w = (ui.available_width() - 2.0).clamp(120.0, 260.0);
                let resp = shell::themed_text_input(
                    ui,
                    t,
                    "settings_host_url",
                    &mut state.staged_host_url,
                    TextInputOptions::new(endpoints::DEFAULT_HOST, host_w),
                );
                if resp.text_response.lost_focus() {
                    if let Ok(v) = endpoints::validate(&state.staged_host_url) {
                        mctx.store.update(|s| s.connection.host_url = v.base);
                        endpoints::configure(mctx.store.get().connection.endpoints());
                        effect.settings_changed = true;
                    }
                }
            }
        },
    );

    // Reconnect now.
    setting_row(
        ui,
        t,
        "Reconnect now",
        SourceTag::Local,
        "Drops the WebSocket and re-polls /health and /api/host/status immediately.",
        |ui| {
            if shell::themed_secondary_button(ui, t, "Reconnect", true).clicked() {
                endpoints::bump();
                effect.toast = Some("Reconnecting to control surface...".into());
            }
        },
    );

    // Read-only live status block.
    let snap = mctx.snap;
    let host = snap.host.as_ref();
    let health_guard = snap.health_host_guard.as_deref().unwrap_or("unknown");
    let run_guard = host
        .and_then(|h| h.run.as_ref())
        .and_then(|r| r.guard.as_deref());
    let mismatch = run_guard.is_some_and(|rg| !rg.eq_ignore_ascii_case(health_guard));
    let backend = mctx
        .ir_feed
        .graph
        .as_ref()
        .map(|g| g.sandbox_backend.as_str())
        .filter(|s| !s.is_empty())
        .or(snap.health_sandbox_backend.as_deref())
        .unwrap_or("unknown");
    let latency = snap
        .surface_latency_ms
        .map(|ms| format!("{ms} ms"))
        .unwrap_or_else(|| "-".into());
    let ws = if mctx.bus.connected {
        "connected"
    } else {
        "reconnecting"
    };
    let session = host
        .map(|h| h.session_id.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let control_mcp = host
        .map(|h| h.control.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let live_targets = host
        .and_then(|h| h.run.as_ref())
        .map(|r| r.live_targets)
        .unwrap_or(0);

    setting_row(
        ui,
        t,
        "Live status",
        SourceTag::ReadOnly,
        "Host guard is set at stack start by PETARD_HOST_TOKEN and protects Pause/Stop/Reset routes.",
        |ui| {
            ui.label(
                RichText::new(format!("Surface: {} ({latency})", endpoints::current().surface_base()))
                    .size(11.5)
                    .color(t.ink),
            );
            ui.label(
                RichText::new(format!("WS: {ws} | Session: {session}"))
                    .size(11.5)
                    .color(t.muted),
            );
            ui.label(
                RichText::new(format!(
                    "Host guard: {health_guard} | Backend: {backend} | Targets: {live_targets}"
                ))
                .size(11.5)
                .color(if mismatch { t.amber } else { t.cyan }),
            );
            if mismatch {
                ui.label(
                    RichText::new(format!(
                        "Guard mismatch: /health={health_guard}, run.guard={}",
                        run_guard.unwrap_or("?")
                    ))
                    .size(11.0)
                    .color(t.amber),
                );
            }
            ui.label(
                RichText::new(format!("Control MCP: {control_mcp}"))
                    .size(11.0)
                    .color(t.muted),
            );
        },
    );

    human_key_row(ui, t, snap.health_human_key.as_deref(), effect);
    read_token_row(ui, t, state);

    if shell::themed_secondary_button(ui, t, "Reset section to defaults", true).clicked() {
        let def = ConnectionSettings::default();
        state.staged_surface_url = def.surface_url.clone();
        state.staged_host_url = def.host_url.clone();
        mctx.store.update(|s| s.connection = def);
        endpoints::configure(mctx.store.get().connection.endpoints());
        effect.settings_changed = true;
    }
}

/// Overwrites a text buffer that held a secret, then empties it.
fn wipe(s: &mut String) {
    drop(crate::github::TransientToken::new(std::mem::take(s)));
}

/// The GitHub read token row's help: what it is for and where Save keeps it.
fn read_token_help(store: Option<&str>) -> String {
    let kept = match store {
        Some(store) => format!("Save keeps it in {store} and sends it to petard-host"),
        None => "Save keeps it in this window only and sends it to petard-host".to_string(),
    };
    format!(
        "A fine-grained GitHub token with read-only access, used to clone private          repositories. {kept}, which holds it in memory and gets it again after a restart.          Classic, OAuth and app tokens are refused. {}",
        crate::github_session::HOW_TO_CREATE
    )
}

/// GitHub read token (#979): paste, Save (checked here, then by petard-host against
/// GitHub), Remove.
fn read_token_row(ui: &mut Ui, t: &Tokens, state: &mut SettingsModalState) {
    let (view, busy, has_token, error, store) = match state.read_token.lock() {
        Ok(g) => (
            g.view.clone(),
            g.busy,
            g.has_token(),
            g.error.clone(),
            g.store_name(),
        ),
        Err(_) => return,
    };
    setting_row(
        ui,
        t,
        "GitHub read token",
        SourceTag::Host,
        &read_token_help(store),
        |ui| {
            ui.label(
                RichText::new(&view.text)
                    .size(12.0)
                    .color(if view.connected { t.cyan } else { t.ink }),
            );
            ui.add_space(6.0);
            let w = (ui.available_width() - 2.0).clamp(120.0, 280.0);
            shell::themed_text_input(
                ui,
                t,
                "settings_github_read_token",
                &mut state.read_token_draft,
                TextInputOptions::new("github_pat_...", w).password(true),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                let ctx = ui.ctx().clone();
                let can_save = !busy && !state.read_token_draft.trim().is_empty();
                if shell::themed_primary_button(ui, t, "Save token", can_save).clicked() {
                    let token = state
                        .read_token
                        .lock()
                        .ok()
                        .and_then(|mut g| g.begin_save(&mut state.read_token_draft));
                    wipe(&mut state.read_token_draft);
                    if let Some(token) = token {
                        crate::github_session::spawn_save(
                            Arc::clone(&state.read_token),
                            token,
                            ctx.clone(),
                        );
                    }
                }
                let can_remove = !busy && (has_token || view.connected);
                if shell::themed_secondary_button(ui, t, "Remove token", can_remove).clicked() {
                    wipe(&mut state.read_token_draft);
                    crate::github_session::spawn_remove(Arc::clone(&state.read_token), ctx);
                }
            });
            if busy {
                ui.label(
                    RichText::new("Checking with GitHub...")
                        .size(11.0)
                        .color(t.muted),
                );
            } else if let Some(err) = error {
                ui.add(egui::Label::new(RichText::new(err).size(11.5).color(t.danger)).wrap());
            }
        },
    );
}

/// One line on whether the stack trusts this app's signing key (#778), and whether it is a
/// warning. `stack` is `GET /health`'s `human_key`: `None` on a stack that has none (or
/// predates the field), so human-only actions are refused there.
fn human_key_state(own: Result<&str, &str>, stack: Option<&str>) -> (String, bool) {
    match (own, stack) {
        (Err(e), _) => (format!("No signing key: {e}"), true),
        (Ok(own), Some(stack)) if own.eq_ignore_ascii_case(stack) => {
            ("The stack trusts this app's key.".into(), false)
        }
        (Ok(_), Some(_)) => (
            "The stack trusts a different key: set PETARD_HUMAN_PUBKEY below and restart it."
                .into(),
            true,
        ),
        (Ok(_), None) => (
            "The stack has no key, so it refuses approve, restore, GitHub read token and model changes. Set PETARD_HUMAN_PUBKEY below in .env and restart it."
                .into(),
            true,
        ),
    }
}

fn human_key_row(
    ui: &mut Ui,
    t: &Tokens,
    stack_key: Option<&str>,
    effect: &mut SettingsModalEffect,
) {
    let status = crate::human_key::status();
    let own = status.public_key.as_deref().map_err(String::as_str);
    let (line, warn) = human_key_state(own, stack_key);
    setting_row(
        ui,
        t,
        "Human signing key",
        SourceTag::ReadOnly,
        "Approve, reject, constraint retirement, snapshot restore, the GitHub read token and model settings are signed with a key that stays on this machine. The stack only gets the public key. Delete the key file and restart the app to rotate it.",
        |ui| {
            ui.label(
                RichText::new(line)
                    .size(11.5)
                    .color(if warn { t.amber } else { t.cyan }),
            );
            if let Ok(public) = own {
                let env_line = format!("{}={public}", crate::human_sig::PUBKEY_ENV);
                ui.label(RichText::new(&env_line).size(11.0).color(t.ink));
                if shell::themed_secondary_button(ui, t, "Copy for .env", true).clicked() {
                    ui.ctx().copy_text(env_line);
                    effect.toast = Some("Copied PETARD_HUMAN_PUBKEY for .env".into());
                }
            }
            if let Some(path) = &status.path {
                ui.label(
                    RichText::new(format!("Key file: {}", path.display()))
                        .size(11.0)
                        .color(t.muted),
                );
            }
        },
    );
}

fn spawn_test_surface(
    base: String,
    in_flight: Arc<AtomicBool>,
    out: Arc<Mutex<Option<TestOutcome>>>,
    ctx: egui::Context,
) {
    if in_flight.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::Builder::new()
        .name("petard-settings-test".into())
        .spawn(move || {
            let url = format!("{base}/health");
            let started = Instant::now();
            let result = match ureq::get(&url).timeout(Duration::from_millis(1500)).call() {
                Ok(resp) => {
                    let ms = started.elapsed().as_millis();
                    match resp.into_json::<Value>() {
                        Ok(v) => {
                            let guard = v
                                .get("host_guard")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            TestOutcome::Ok(format!("ok - host_guard {guard} - {ms} ms"))
                        }
                        Err(e) => TestOutcome::Err(format!("bad /health JSON: {e}")),
                    }
                }
                Err(e) => TestOutcome::Err(format!("unreachable: {e}")),
            };
            if let Ok(mut g) = out.lock() {
                *g = Some(result);
            }
            in_flight.store(false, Ordering::Release);
            ctx.request_repaint();
        })
        .ok();
}

fn draw_run_page(
    ui: &mut Ui,
    state: &mut SettingsModalState,
    mctx: &mut ModalContext<'_>,
    effect: &mut SettingsModalEffect,
) {
    let t = mctx.t;
    let prefs = mctx.store.get();
    let host = mctx.snap.host.as_ref();
    let has_project = host.and_then(|h| h.project.as_ref()).is_some();

    // Active project step mode (Host).
    let active_mode = mctx
        .run_store
        .lock()
        .ok()
        .and_then(|g| match &g.view {
            transport::HostRunView::Live(s) => Some(s.mode),
            _ => None,
        })
        .unwrap_or_default();
    let mode_op = state.mode_op.lock().map(|g| g.clone()).unwrap_or_default();

    let step_mode_options = [
        SegmentOption::new(StepMode::SemanticStep, StepMode::SemanticStep.label())
            .short("Semantic"),
        SegmentOption::new(StepMode::ToolStep, StepMode::ToolStep.label()).short("Tool"),
        SegmentOption::new(StepMode::MutationGate, StepMode::MutationGate.label()).short("Gate"),
    ];

    setting_row(
        ui,
        t,
        "Step mode (active project)",
        SourceTag::Host,
        "Live host run mode for the active project (same control as the bottom bar).",
        |ui| {
            if !has_project {
                ui.label(RichText::new("No project").size(12.0).color(t.muted));
            } else {
                let mut selected_mode = active_mode;
                if shell::themed_segmented_control(
                    ui,
                    t,
                    "settings_active_step_mode",
                    &mut selected_mode,
                    &step_mode_options,
                )
                .changed
                {
                    let store = Arc::clone(mctx.run_store);
                    let op_slot = Arc::clone(&state.mode_op);
                    let ctx = ui.ctx().clone();
                    if let Ok(mut g) = op_slot.lock() {
                        *g = HostOpState::Applying;
                    }
                    transport::dispatch_mode_async(store, selected_mode, ctx.clone());
                    // Reflect applied state on next status update.
                    if let Ok(mut g) = op_slot.lock() {
                        *g = HostOpState::Applied;
                    };
                }
                draw_host_op_status(ui, t, &mode_op);
            }
        },
    );

    // Default step mode for new projects (Host + Local).
    let default_mode_op = state
        .default_mode_op
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    setting_row(
        ui,
        t,
        "Default step mode (new projects)",
        SourceTag::Host,
        "Saved locally and applied to host via scope=default for every newly created project.",
        |ui| {
            let mut default_mode = prefs.run.default_step_mode;
            if shell::themed_segmented_control(
                ui,
                t,
                "settings_default_step_mode",
                &mut default_mode,
                &step_mode_options,
            )
            .changed
            {
                mctx.store
                    .update(|s| s.run.default_step_mode = default_mode);
                effect.settings_changed = true;
                let store = Arc::clone(mctx.run_store);
                let op_slot = Arc::clone(&state.default_mode_op);
                let ctx = ui.ctx().clone();
                if let Ok(mut g) = op_slot.lock() {
                    *g = HostOpState::Applying;
                }
                std::thread::Builder::new()
                    .name("petard-default-mode".into())
                    .spawn(move || {
                        let res = transport::apply_default_mode_blocking(&store, default_mode);
                        if let Ok(mut g) = op_slot.lock() {
                            *g = match res {
                                Ok(()) => HostOpState::Applied,
                                Err(e) => HostOpState::Error(e),
                            };
                        }
                        ctx.request_repaint();
                    })
                    .ok();
            }
            draw_host_op_status(ui, t, &default_mode_op);
        },
    );

    // Fix-loop hard break (Host + Local).
    let fix_loop_op = state
        .fix_loop_op
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let mut hard_break = prefs.run.hard_break_on_fix_loop_close;
    setting_row(
        ui,
        t,
        "Hard break on fix-loop close",
        SourceTag::Host,
        HARD_BREAK_DESCRIPTION,
        |ui| {
            if shell::themed_toggle(
                ui,
                t,
                "settings_hard_break_fix_loop",
                &mut hard_break,
                "Enabled",
            )
            .changed()
                && select_hard_break(mctx.store, hard_break, &state.fix_loop_op)
            {
                effect.settings_changed = true;
                let store = Arc::clone(mctx.run_store);
                let op_slot = Arc::clone(&state.fix_loop_op);
                let ctx = ui.ctx().clone();
                std::thread::Builder::new()
                    .name("petard-fix-loop-policy".into())
                    .spawn(move || {
                        let res = transport::apply_fix_loop_policy_blocking(&store, hard_break);
                        if let Ok(mut g) = op_slot.lock() {
                            *g = match res {
                                Ok(()) => HostOpState::Applied,
                                Err(e) => HostOpState::Error(e),
                            };
                        }
                        ctx.request_repaint();
                    })
                    .ok();
            }
            draw_host_op_status(ui, t, &fix_loop_op);
        },
    );

    // Stop behavior (Local).
    setting_row(
        ui,
        t,
        "When stopping with a live target",
        SourceTag::Local,
        "Ask opens the Keep / Kill popover; Keep frozen or Kill dispatches directly.",
        |ui| {
            let mut stop_behavior = prefs.run.stop_behavior;
            let stop_opts = [
                SegmentOption::new(StopBehavior::Ask, "Ask"),
                SegmentOption::new(StopBehavior::KeepFrozen, "Keep frozen").short("Keep"),
                SegmentOption::new(StopBehavior::Kill, "Kill"),
            ];
            if shell::themed_segmented_control(
                ui,
                t,
                "settings_stop_behavior",
                &mut stop_behavior,
                &stop_opts,
            )
            .changed
            {
                mctx.store.update(|s| s.run.stop_behavior = stop_behavior);
                effect.settings_changed = true;
            }
        },
    );

    draw_model_section(ui, state, mctx, effect);

    if shell::themed_secondary_button(ui, t, "Reset section to defaults", true).clicked() {
        mctx.store.update(|s| {
            s.run = RunSettings::default();
            s.model = ModelSettings::default();
        });
        state.stage_model(&ModelSettings::default());
        state.key_draft.clear();
        let clear_host_key = state
            .provider_keys
            .lock()
            .map(|mut keys| keys.forget_all())
            .unwrap_or(false);
        effect.settings_changed = true;
        spawn_rounds_post(8, ui.ctx().clone());
        if clear_host_key {
            spawn_model_key(state, ui.ctx().clone(), "stub", None);
        }
    }
}

fn draw_model_section(
    ui: &mut Ui,
    state: &mut SettingsModalState,
    mctx: &mut ModalContext<'_>,
    effect: &mut SettingsModalEffect,
) {
    let t = mctx.t;
    ensure_model_fetch(state, ui.ctx());
    let live = state.model_live.lock().ok().and_then(|g| g.clone());
    let host = mctx.snap.host.as_ref();
    let live_line = if let Some(view) = live.as_ref() {
        let ready = if view.provider_ready {
            "ready"
        } else {
            "not ready"
        };
        format!(
            "{} - {} (fast: {}) - {ready} - {}",
            non_empty(&view.provider, "-"),
            non_empty(&view.model, "-"),
            non_empty(&view.fast_model, "-"),
            view.key_label(),
        )
    } else if let Some(h) = host {
        let ready = if h.provider_ready {
            "ready"
        } else {
            "not ready"
        };
        let reasoning = h.reasoning_effort.trim();
        let reasoning_bit = if reasoning.is_empty() {
            String::new()
        } else {
            format!(", reasoning: {reasoning}")
        };
        format!(
            "{} - {} (fast: {}{reasoning_bit}) - {ready}",
            non_empty(&h.provider, "-"),
            non_empty(&h.model, "-"),
            non_empty(&h.fast_model, "-"),
        )
    } else {
        "Offline".into()
    };

    setting_row(
        ui,
        t,
        "Provider",
        SourceTag::Host,
        "Saved in settings.json and applied to the host. Env is used until you Apply.",
        |ui| {
            ui.label(RichText::new(live_line).size(12.0).color(t.ink));
            ui.add_space(6.0);
            let before = state.staged_provider.clone();
            let provider_opts: Vec<DropdownOption<'_>> = MODEL_PROVIDERS
                .iter()
                .map(|id| DropdownOption::new(id, id))
                .collect();
            shell::themed_dropdown(
                ui,
                t,
                "settings_model_provider",
                &mut state.staged_provider,
                &provider_opts,
                ui.available_width().min(192.0),
            );
            clear_draft_if_provider_changed(state, &before);
        },
    );

    setting_row(
        ui,
        t,
        "Model",
        SourceTag::Host,
        "Primary model id. Leave empty to use the provider default.",
        |ui| {
            let w = (ui.available_width() - 2.0).clamp(120.0, 280.0);
            shell::themed_text_input(
                ui,
                t,
                "settings_model_id",
                &mut state.staged_model,
                TextInputOptions::new("provider default", w),
            );
        },
    );
    setting_row(
        ui,
        t,
        "Fast model",
        SourceTag::Host,
        "Faster model used after the first live proof. Leave empty for the provider default.",
        |ui| {
            let w = (ui.available_width() - 2.0).clamp(120.0, 280.0);
            shell::themed_text_input(
                ui,
                t,
                "settings_fast_model_id",
                &mut state.staged_fast,
                TextInputOptions::new("provider default", w),
            );
        },
    );
    setting_row(
        ui,
        t,
        "Base URL",
        SourceTag::Host,
        "Optional API base. Leave empty for the provider default.",
        |ui| {
            let w = (ui.available_width() - 2.0).clamp(120.0, 280.0);
            shell::themed_text_input(
                ui,
                t,
                "settings_model_base_url",
                &mut state.staged_base,
                TextInputOptions::new("https://", w),
            );
        },
    );
    setting_row(
        ui,
        t,
        "Chat rounds",
        SourceTag::Host,
        "The whole budget for one chat turn. The next turn uses this number. No restart.",
        |ui| {
            let mut rounds = state.staged_rounds as i32;
            if shell::themed_stepper_i32(
                ui,
                t,
                "settings_chat_rounds",
                &mut rounds,
                1..=(MODEL_ROUNDS_MAX as i32),
                "",
            )
            .changed()
                && rounds as u32 != state.staged_rounds
            {
                let next_rounds = rounds as u32;
                state.staged_rounds = next_rounds;
                mctx.store.update(|s| {
                    s.model.max_rounds = next_rounds;
                    s.model.rounds_set = true;
                });
                effect.settings_changed = true;
                spawn_rounds_post(next_rounds, ui.ctx().clone());
            }
        },
    );

    let saved = mctx.store.get().model;
    setting_row(
        ui,
        t,
        "Fast lane",
        SourceTag::Host,
        "Short follow-ups to a live session (under 80 characters, no attachments, no model or \
         effort chosen in the composer) start on the fast model, and switch to the main model \
         when they need more. Needs a fast model. Applies right away.",
        |ui| {
            let mut on = saved.fast_lane;
            if shell::themed_toggle(ui, t, "settings_fast_lane", &mut on, "Enabled").changed() {
                mctx.store.update(|s| {
                    s.model.fast_lane = on;
                    s.model.fast_lane_set = true;
                });
                effect.settings_changed = true;
                let ctx = ui.ctx().clone();
                std::thread::Builder::new()
                    .name("petard-fast-lane".into())
                    .spawn(move || {
                        let _ =
                            crate::transport::post_model(&serde_json::json!({ "fast_lane": on }));
                        ctx.request_repaint();
                    })
                    .ok();
            }
        },
    );

    let busy = state.model_in_flight.load(Ordering::Acquire);
    setting_row(
        ui,
        t,
        "Apply model",
        SourceTag::Host,
        "Posts the fields above. The key, if this window has one for the provider, is sent on its own route.",
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                let ctx = ui.ctx().clone();
                if shell::themed_primary_button(ui, t, "Apply", !busy).clicked() {
                    apply_staged_model(state, mctx, ctx.clone());
                    effect.settings_changed = true;
                }
                if shell::themed_secondary_button(ui, t, "Test", !busy).clicked() {
                    spawn_model_test(state, ctx);
                }
            });
            paint_model_result(ui, t, state);
        },
    );

    let hide_key = matches!(state.staged_provider.as_str(), "stub" | "scripted");
    if !hide_key {
        setting_row(ui, t, "API key", SourceTag::Host, &key_help(state), |ui| {
            let key_status = key_status_line(state, live.as_ref());
            ui.label(RichText::new(key_status).size(12.0).color(t.ink));
            ui.add_space(6.0);
            let w = (ui.available_width() - 2.0).clamp(120.0, 280.0);
            shell::themed_text_input(
                ui,
                t,
                "settings_model_api_key",
                &mut state.key_draft,
                TextInputOptions::new("API key", w).password(true),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                let ctx = ui.ctx().clone();
                let can_save = !busy && !state.key_draft.trim().is_empty();
                if shell::themed_primary_button(ui, t, "Save key", can_save).clicked() {
                    let key = std::mem::take(&mut state.key_draft);
                    let provider = state.staged_provider.clone();
                    let remembered = state
                        .provider_keys
                        .lock()
                        .map(|mut keys| keys.remember(&provider, &key))
                        .unwrap_or(false);
                    if remembered {
                        spawn_model_key(state, ctx.clone(), &provider, Some(key));
                    }
                }
                if shell::themed_secondary_button(ui, t, "Clear key", !busy).clicked() {
                    state.key_draft.clear();
                    let provider = state.staged_provider.clone();
                    if let Ok(mut keys) = state.provider_keys.lock() {
                        keys.forget(&provider);
                    }
                    spawn_model_key(state, ctx, &provider, None);
                }
            });
            if let Some(caption) = state
                .provider_keys
                .lock()
                .ok()
                .and_then(|keys| keys.held_caption())
            {
                ui.label(RichText::new(caption).size(11.0).color(t.muted));
            }
        });
    }
}

/// The API key row's help: where Save keeps the key.
fn key_help(state: &SettingsModalState) -> String {
    let store = state
        .provider_keys
        .lock()
        .ok()
        .and_then(|keys| keys.store_name());
    match store {
        Some(store) => format!(
            "Masked. Save sends it to the host and keeps it in {store} for the selected provider, so it is sent again after a restart. It is never written to settings.json."
        ),
        None => "Masked. Save keeps it in this window for the selected provider and sends it to the host. It is not written to settings.json or an OS keystore.".into(),
    }
}

fn staged_model_settings(state: &SettingsModalState, current: &ModelSettings) -> ModelSettings {
    ModelSettings {
        provider: state.staged_provider.clone(),
        model: state.staged_model.clone(),
        fast_model: state.staged_fast.clone(),
        base_url: state.staged_base.clone(),
        max_rounds: state.staged_rounds,
        applied: true,
        ..current.clone()
    }
}

pub(crate) fn spawn_auto_summarize_post(model: ModelSettings, ctx: egui::Context) {
    let body = model.auto_summarize_body();
    std::thread::Builder::new()
        .name("petard-auto-summarize".into())
        .spawn(move || {
            let _ = crate::transport::post_model(&body);
            ctx.request_repaint();
        })
        .ok();
}

fn spawn_rounds_post(rounds: u32, ctx: egui::Context) {
    let body = ModelSettings::chat_rounds_body(rounds);
    std::thread::Builder::new()
        .name("petard-chat-rounds".into())
        .spawn(move || {
            let _ = crate::transport::post_model(&body);
            ctx.request_repaint();
        })
        .ok();
}

fn apply_staged_model(
    state: &mut SettingsModalState,
    mctx: &mut ModalContext<'_>,
    ctx: egui::Context,
) {
    let current = mctx.store.get().model;
    let prefs = staged_model_settings(state, &current);
    let mut full = mctx.store.get();
    full.model = prefs;
    full = full.clamp();
    let saved = full.model.clone();
    mctx.store.update(|s| s.model = saved.clone());
    mctx.store.flush();
    state.stage_model(&saved);
    let provider = saved.provider.clone();
    let source = state
        .model_live
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|v| v.key_source.clone()));
    let follow = state
        .provider_keys
        .lock()
        .map(|keys| keys.on_apply(&provider, source.as_deref()))
        .unwrap_or(KeyPost::Leave);
    spawn_model_post(state, ctx, saved.post_body(), follow, provider);
}

fn clear_draft_if_provider_changed(state: &mut SettingsModalState, before: &str) {
    if state.staged_provider != before {
        state.key_draft.clear();
    }
}

fn key_status_line(state: &SettingsModalState, live: Option<&ModelPublicView>) -> String {
    let held = state
        .provider_keys
        .lock()
        .map(|keys| keys.has(&state.staged_provider))
        .unwrap_or(false);
    if held {
        return "Key set".into();
    }
    if let Some(view) = live {
        if view.provider == state.staged_provider && view.key_configured {
            return view.key_label().to_string();
        }
    }
    "No key".into()
}

fn spawn_model_post(
    state: &SettingsModalState,
    ctx: egui::Context,
    body: serde_json::Value,
    follow: KeyPost,
    provider: String,
) {
    if state
        .model_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if let Ok(mut g) = state.model_result.lock() {
        *g = None;
    }
    let in_flight = Arc::clone(&state.model_in_flight);
    let slot = Arc::clone(&state.model_result);
    let live = Arc::clone(&state.model_live);
    let keys = Arc::clone(&state.provider_keys);
    std::thread::spawn(move || {
        let outcome = match crate::transport::post_model(&body) {
            Ok((code, val)) if (200..300).contains(&code) => {
                if let Some(view) = ModelPublicView::from_json(&val) {
                    if let Ok(mut g) = live.lock() {
                        *g = Some(view);
                    }
                }
                match follow_key(&keys, &live, &provider, follow) {
                    Ok(()) => TestOutcome::Ok("Applied".into()),
                    Err(e) => TestOutcome::Err(e),
                }
            }
            Ok((code, val)) => {
                let err = val
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("request rejected");
                TestOutcome::Err(format!("HTTP {code}: {err}"))
            }
            Err(e) => TestOutcome::Err(e),
        };
        if let Ok(mut g) = slot.lock() {
            *g = Some(outcome);
        }
        in_flight.store(false, Ordering::Release);
        ctx.request_repaint();
    });
}

fn follow_key(
    keys: &Arc<Mutex<PopupKeys>>,
    live: &Arc<Mutex<Option<ModelPublicView>>>,
    provider: &str,
    follow: KeyPost,
) -> Result<(), String> {
    let result = match follow {
        KeyPost::Leave => return Ok(()),
        KeyPost::Set(key) => crate::transport::post_model_key(key),
        KeyPost::Clear => crate::transport::post_model_key_clear(),
    };
    match result {
        Ok((code, val)) if (200..300).contains(&code) => {
            if let Some(view) = ModelPublicView::from_json(&val) {
                if let Ok(mut g) = live.lock() {
                    *g = Some(view);
                }
            }
            if let Ok(mut g) = keys.lock() {
                if follow_was_clear(&val) {
                    g.note_cleared();
                } else {
                    g.note_posted(provider);
                }
            }
            Ok(())
        }
        Ok((code, val)) => {
            let err = val
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("request rejected");
            Err(format!("HTTP {code}: {err}"))
        }
        Err(e) => Err(e),
    }
}

fn follow_was_clear(val: &serde_json::Value) -> bool {
    val.get("key_configured")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
}

fn spawn_model_test(state: &SettingsModalState, ctx: egui::Context) {
    if state
        .model_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let in_flight = Arc::clone(&state.model_in_flight);
    let slot = Arc::clone(&state.model_result);
    let live = Arc::clone(&state.model_live);
    std::thread::spawn(move || {
        let outcome = match crate::transport::post_model_test() {
            Ok((code, val)) if (200..300).contains(&code) => {
                if let Some(view) = ModelPublicView::from_json(&val) {
                    let message = if view.message.is_empty() {
                        view.key_label().to_string()
                    } else {
                        view.message.clone()
                    };
                    if let Ok(mut g) = live.lock() {
                        *g = Some(view);
                    }
                    TestOutcome::Ok(message)
                } else {
                    TestOutcome::Err(format!("HTTP {code}"))
                }
            }
            Ok((code, val)) => {
                let err = val
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("request rejected");
                TestOutcome::Err(format!("HTTP {code}: {err}"))
            }
            Err(e) => TestOutcome::Err(e),
        };
        if let Ok(mut g) = slot.lock() {
            *g = Some(outcome);
        }
        in_flight.store(false, Ordering::Release);
        ctx.request_repaint();
    });
}

fn spawn_model_key(
    state: &SettingsModalState,
    ctx: egui::Context,
    provider: &str,
    key: Option<String>,
) {
    if state
        .model_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let in_flight = Arc::clone(&state.model_in_flight);
    let slot = Arc::clone(&state.model_result);
    let live = Arc::clone(&state.model_live);
    let keys = Arc::clone(&state.provider_keys);
    let provider = provider.to_string();
    let clearing = key.is_none();
    std::thread::spawn(move || {
        let result = match key {
            Some(k) => crate::transport::post_model_key(k),
            None => crate::transport::post_model_key_clear(),
        };
        let outcome = match result {
            Ok((code, val)) if (200..300).contains(&code) => {
                if let Some(view) = ModelPublicView::from_json(&val) {
                    let message = view.key_label().to_string();
                    if let Ok(mut g) = live.lock() {
                        *g = Some(view);
                    }
                    if let Ok(mut g) = keys.lock() {
                        if clearing {
                            g.note_cleared();
                        } else {
                            g.note_posted(&provider);
                        }
                    }
                    TestOutcome::Ok(message)
                } else {
                    TestOutcome::Err(format!("HTTP {code}"))
                }
            }
            Ok((code, val)) => {
                let err = val
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("request rejected");
                TestOutcome::Err(format!("HTTP {code}: {err}"))
            }
            Err(e) => TestOutcome::Err(e),
        };
        if let Ok(mut g) = slot.lock() {
            *g = Some(outcome);
        }
        in_flight.store(false, Ordering::Release);
        ctx.request_repaint();
    });
}

fn ensure_model_fetch(state: &SettingsModalState, ctx: &egui::Context) {
    if state
        .model_fetch_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let live = Arc::clone(&state.model_live);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        if let Ok(val) = crate::transport::get_model() {
            if let Some(view) = ModelPublicView::from_json(&val) {
                if let Ok(mut g) = live.lock() {
                    *g = Some(view);
                }
                ctx.request_repaint();
            }
        }
    });
}

fn paint_model_result(ui: &mut Ui, t: &Tokens, state: &SettingsModalState) {
    let Some(outcome) = state.model_result.lock().ok().and_then(|g| g.clone()) else {
        return;
    };
    let (text, color) = match outcome {
        TestOutcome::Ok(msg) => (msg, t.ok),
        TestOutcome::Err(msg) => (msg, t.danger),
    };
    ui.label(RichText::new(text).size(11.0).color(color));
}

const HARD_BREAK_DESCRIPTION: &str = "Off (default): after a fix is verified and projected, the \
     agent keeps working until it finishes on its own. On: the turn stops immediately once a \
     fix is verified and projected.";

/// Saves the fix-loop policy and marks the host op as applying; the caller posts it. Returns
/// false when the saved value already matches.
fn select_hard_break(store: &mut SettingsStore, on: bool, op: &Arc<Mutex<HostOpState>>) -> bool {
    if store.get().run.hard_break_on_fix_loop_close == on {
        return false;
    }
    store.update(|s| s.run.hard_break_on_fix_loop_close = on);
    if let Ok(mut g) = op.lock() {
        *g = HostOpState::Applying;
    }
    true
}

fn draw_host_op_status(ui: &mut Ui, t: &Tokens, op: &HostOpState) {
    match op {
        HostOpState::Idle => {}
        HostOpState::Applying => {
            ui.label(RichText::new("Applying...").size(11.0).color(t.muted));
        }
        HostOpState::Applied => {
            ui.label(RichText::new("Applied").size(11.0).color(t.ok));
        }
        HostOpState::Error(msg) => {
            ui.label(RichText::new(msg).size(11.0).color(t.danger));
        }
    }
}

fn draw_display_page(ui: &mut Ui, mctx: &mut ModalContext<'_>, effect: &mut SettingsModalEffect) {
    let t = mctx.t;
    let prefs = mctx.store.get();

    // UI scale slider (80-150%, step 10, + Reset).
    let mut pct = (prefs.display.ui_scale * 100.0).round() as i32;
    setting_row(
        ui,
        t,
        "UI scale",
        SourceTag::Local,
        "Live zoom factor synced with Ctrl+= / Ctrl+- / Ctrl+0.",
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                let min_p = (UI_SCALE_MIN * 100.0).round() as i32;
                let max_p = (UI_SCALE_MAX * 100.0).round() as i32;
                let slider_w = (ui.available_width() - 68.0).clamp(110.0, 172.0);
                if shell::themed_slider_i32(
                    ui,
                    t,
                    "settings_ui_scale",
                    &mut pct,
                    min_p..=max_p,
                    10,
                    "%",
                    slider_w,
                )
                .changed()
                {
                    let scale = settings::clamp_ui_scale(pct as f32 / 100.0);
                    mctx.store.update(|s| s.display.ui_scale = scale);
                    effect.settings_changed = true;
                }
                if shell::themed_secondary_button(ui, t, "Reset", true).clicked() {
                    mctx.store.update(|s| s.display.ui_scale = 1.0);
                    effect.settings_changed = true;
                }
            });
        },
    );

    // Code font size stepper (11..=16).
    let mut font_sz = prefs.display.code_font_size.round() as i32;
    setting_row(
        ui,
        t,
        "Code / diff font size",
        SourceTag::Local,
        "Monospace font size in the Review diff pane (11-16 pt).",
        |ui| {
            let min_f = CODE_FONT_MIN as i32;
            let max_f = CODE_FONT_MAX as i32;
            if shell::themed_stepper_i32(
                ui,
                t,
                "settings_code_font_size",
                &mut font_sz,
                min_f..=max_f,
                " pt",
            )
            .changed()
            {
                mctx.store
                    .update(|s| s.display.code_font_size = font_sz as f32);
                effect.settings_changed = true;
            }
        },
    );

    let mut derived = prefs.display.show_derived_edges;
    setting_row(
        ui,
        t,
        "IR graph: show derived memory edges",
        SourceTag::Local,
        "Shows dashed derived containment edges between addresses and memory regions.",
        |ui| {
            if shell::themed_toggle(ui, t, "settings_ir_derived_edges", &mut derived, "Enabled")
                .changed()
            {
                mctx.store
                    .update(|s| s.display.show_derived_edges = derived);
                effect.settings_changed = true;
            }
        },
    );

    let mut auto_fit = prefs.display.auto_fit;
    setting_row(
        ui,
        t,
        "IR graph: auto-fit when cards change",
        SourceTag::Local,
        "Automatically refits the IR graph viewport when the node set changes.",
        |ui| {
            if shell::themed_toggle(ui, t, "settings_ir_auto_fit", &mut auto_fit, "Enabled")
                .changed()
            {
                mctx.store.update(|s| s.display.auto_fit = auto_fit);
                effect.settings_changed = true;
            }
        },
    );

    let mut past = prefs.display.show_past_processes;
    setting_row(
        ui,
        t,
        "IR graph: show past processes by default",
        SourceTag::Local,
        "Initial visibility for exited/reset processes in the IR graph.",
        |ui| {
            if shell::themed_toggle(ui, t, "settings_ir_past_processes", &mut past, "Enabled")
                .changed()
            {
                mctx.store.update(|s| s.display.show_past_processes = past);
                effect.settings_changed = true;
                effect.show_past_processes_changed = Some(past);
            }
        },
    );

    if shell::themed_secondary_button(ui, t, "Reset section to defaults", true).clicked() {
        let def = DisplaySettings::default();
        let past_def = def.show_past_processes;
        mctx.store.update(|s| s.display = def);
        effect.settings_changed = true;
        effect.show_past_processes_changed = Some(past_def);
    }
}

fn draw_projects_page(ui: &mut Ui, mctx: &mut ModalContext<'_>, effect: &mut SettingsModalEffect) {
    let t = mctx.t;
    let prefs = mctx.store.get();

    setting_row(
        ui,
        t,
        "Default toolchain",
        SourceTag::Local,
        "Preselected in New Project. Clone Repo detects the toolchain from the repository.",
        |ui| {
            let mut toolchain = prefs.projects.default_toolchain.clone();
            let tc_opts: Vec<DropdownOption<'_>> = crate::entry::flows::TOOLCHAINS
                .iter()
                .map(|(id, label)| DropdownOption::new(id, label))
                .collect();
            if shell::themed_dropdown(
                ui,
                t,
                "settings_default_toolchain",
                &mut toolchain,
                &tc_opts,
                ui.available_width().min(192.0),
            )
            .changed
            {
                mctx.store
                    .update(|s| s.projects.default_toolchain = toolchain);
                effect.settings_changed = true;
            }
        },
    );

    let mut reopen = prefs.projects.reopen_last_on_startup;
    setting_row(
        ui,
        t,
        "Reopen last project on startup",
        SourceTag::Local,
        "Skips Entry and opens the most recent project of this sandbox. --entry still shows Entry.",
        |ui| {
            if shell::themed_toggle(
                ui,
                t,
                "settings_projects_reopen_last",
                &mut reopen,
                "Enabled",
            )
            .changed()
            {
                mctx.store
                    .update(|s| s.projects.reopen_last_on_startup = reopen);
                effect.settings_changed = true;
            }
        },
    );

    let mut drafts = prefs.projects.keep_drafts_in_recents;
    setting_row(
        ui,
        t,
        "Keep unsent composer drafts in Recents",
        SourceTag::Local,
        "Saves an unsent Agents message with the project in recents.json and restores it on reopen.",
        |ui| {
            if shell::themed_toggle(
                ui,
                t,
                "settings_projects_keep_drafts",
                &mut drafts,
                "Enabled",
            )
            .changed()
            {
                mctx.store
                    .update(|s| s.projects.keep_drafts_in_recents = drafts);
                effect.settings_changed = true;
            }
        },
    );

    if shell::themed_secondary_button(ui, t, "Reset section to defaults", true).clicked() {
        mctx.store
            .update(|s| s.projects = crate::settings::ProjectsSettings::default());
        effect.settings_changed = true;
    }
}

fn draw_layout_page(ui: &mut Ui, mctx: &mut ModalContext<'_>, effect: &mut SettingsModalEffect) {
    let t = mctx.t;
    let prefs = mctx.store.get();

    setting_row(
        ui,
        t,
        "Sidebar",
        SourceTag::Local,
        "Synced with the titlebar panel-left toggle and Ctrl+B.",
        |ui| {
            let mut sidebar = prefs.layout.sidebar_collapsed;
            let opts = [
                SegmentOption::new(None, "Auto"),
                SegmentOption::new(Some(false), "Expanded").short("Expand"),
                SegmentOption::new(Some(true), "Collapsed").short("Collapse"),
            ];
            if shell::themed_segmented_control(
                ui,
                t,
                "settings_layout_sidebar",
                &mut sidebar,
                &opts,
            )
            .changed
            {
                mctx.store.update(|s| s.layout.sidebar_collapsed = sidebar);
                effect.settings_changed = true;
                effect.sidebar_changed = Some(sidebar);
            }
        },
    );

    setting_row(
        ui,
        t,
        "Start page",
        SourceTag::Local,
        "Initial navigation page on launch (PETARD_UI_NAV still overrides).",
        |ui| {
            let mut start_page = prefs.layout.start_page;
            let opts = [
                SegmentOption::new(StartPage::Agents, "Agents"),
                SegmentOption::new(StartPage::Memory, "Memory").short("Mem"),
                SegmentOption::new(StartPage::IrGraph, "IR Graph").short("IR"),
                SegmentOption::new(StartPage::Facts, "Facts"),
                SegmentOption::new(StartPage::Console, "Console"),
            ];
            if shell::themed_segmented_control(
                ui,
                t,
                "settings_layout_start_page",
                &mut start_page,
                &opts,
            )
            .changed
            {
                mctx.store.update(|s| s.layout.start_page = start_page);
                effect.settings_changed = true;
            }
        },
    );

    let mut remember_review = prefs.layout.remember_review_layout;
    setting_row(
        ui,
        t,
        "Remember side panel mode, width and tab",
        SourceTag::Local,
        "Persists the side panel's docked/expanded mode, width and active tab across relaunches.",
        |ui| {
            if shell::themed_toggle(
                ui,
                t,
                "settings_layout_remember_review",
                &mut remember_review,
                "Enabled",
            )
            .changed()
            {
                mctx.store
                    .update(|s| s.layout.remember_review_layout = remember_review);
                effect.settings_changed = true;
            }
        },
    );

    let mut restore_win = prefs.layout.restore_window_geometry;
    setting_row(
        ui,
        t,
        "Restore window size and position",
        SourceTag::Local,
        "Applies on next launch. PETARD_UI_FRESH_WINDOW=1 always opens 1280x800 centered.",
        |ui| {
            if shell::themed_toggle(
                ui,
                t,
                "settings_layout_restore_window",
                &mut restore_win,
                "Enabled",
            )
            .changed()
            {
                mctx.store
                    .update(|s| s.layout.restore_window_geometry = restore_win);
                effect.settings_changed = true;
            }
        },
    );

    if shell::themed_secondary_button(ui, t, "Reset section to defaults", true).clicked() {
        let def = LayoutSettings::default();
        let sb_def = def.sidebar_collapsed;
        mctx.store.update(|s| s.layout = def);
        effect.settings_changed = true;
        effect.sidebar_changed = Some(sb_def);
    }
}

fn draw_shortcuts_page(ui: &mut Ui, t: &Tokens) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Keyboard shortcuts").size(13.5).color(t.ink));
        source_tag(ui, t, SourceTag::ReadOnly);
    });
    ui.label(
        RichText::new(
            "Reference generated from Petard's single shortcut registry. By design, there is no single-key Approve shortcut in Review.",
        )
        .size(12.0)
        .color(t.muted),
    );
    ui.add_space(4.0);

    for &scope in ShortcutScope::ALL {
        ui.label(
            RichText::new(scope.title())
                .size(12.0)
                .strong()
                .color(t.purple),
        );
        for entry in SHORTCUTS.iter().filter(|e| e.scope == scope) {
            let row_w = ui.available_width().max(1.0);
            let chord_galley = ui.painter().layout_no_wrap(
                entry.chord.to_string(),
                egui::FontId::monospace(11.5),
                t.ink,
            );
            let chip_w = chord_galley.size().x + 14.0;
            let action_w = (row_w - chip_w - 14.0).max(80.0);
            ui.horizontal(|ui| {
                Frame::NONE
                    .fill(shell::CONTROL_BG)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(7, 3))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(entry.chord)
                                .monospace()
                                .size(11.5)
                                .color(t.ink),
                        );
                    });
                ui.add_space(6.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(action_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_max_width(action_w);
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                        ui.add(
                            egui::Label::new(RichText::new(entry.action).size(12.0).color(t.muted))
                                .wrap(),
                        );
                    },
                );
            });
        }
        ui.add_space(8.0);
    }
}

fn draw_about_page(
    ui: &mut Ui,
    state: &mut SettingsModalState,
    mctx: &mut ModalContext<'_>,
    effect: &mut SettingsModalEffect,
) {
    let t = mctx.t;
    let snap = mctx.snap;
    let host = snap.host.as_ref();

    setting_row(
        ui,
        t,
        "Petard UI",
        SourceTag::ReadOnly,
        "Compiled binary version, git SHA, build profile, and target triple.",
        |ui| {
            ui.label(
                RichText::new(format!(
                    "{APP_NAME} {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    env!("PETARD_GIT_SHA")
                ))
                .size(12.0)
                .color(t.ink),
            );
            ui.label(
                RichText::new(format!(
                    "{} | {}",
                    env!("PETARD_BUILD_PROFILE"),
                    env!("PETARD_TARGET")
                ))
                .size(11.0)
                .color(t.muted),
            );
        },
    );

    let host_ver = host
        .map(|h| h.version.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("unknown (stack predates version field)");
    let ctrl_ver = snap
        .health_version
        .as_deref()
        .filter(|v| !v.is_empty())
        .unwrap_or("unknown (stack predates version field)");
    setting_row(
        ui,
        t,
        "Host & control versions",
        SourceTag::ReadOnly,
        "Reported by /api/host/status and /health.",
        |ui| {
            ui.label(
                RichText::new(format!("Host: {host_ver}"))
                    .size(11.5)
                    .color(t.ink),
            );
            ui.label(
                RichText::new(format!("Control: {ctrl_ver}"))
                    .size(11.5)
                    .color(t.muted),
            );
        },
    );

    let settings_path_owned = mctx.store.path().map(Path::to_path_buf);
    setting_row(
        ui,
        t,
        "Settings file",
        SourceTag::Local,
        "Versioned local preferences file (never stores tokens or secrets).",
        |ui| {
            let path_display = settings_path_owned
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(in-memory only)".into());
            ui.label(
                RichText::new(path_display)
                    .monospace()
                    .size(11.0)
                    .color(t.muted),
            );
            if let Some(path) = settings_path_owned.as_deref() {
                ui.add_space(4.0);
                if shell::themed_secondary_button(ui, t, "Open folder", true).clicked() {
                    open_settings_folder(path);
                }
            }
        },
    );

    setting_row(
        ui,
        t,
        "Diagnostics",
        SourceTag::ReadOnly,
        "Copies plain-text JSON with UI/host/control versions, guard state, and local settings (no tokens).",
        |ui| {
            if shell::themed_secondary_button(ui, t, "Copy diagnostics", true).clicked() {
                let diag =
                    build_diagnostics_json(snap, mctx.ir_feed, mctx.bus, &mctx.store.get());
                ui.ctx().copy_text(
                    serde_json::to_string_pretty(&diag).unwrap_or_else(|_| diag.to_string()),
                );
                state.copied_notice_until = Some(Instant::now() + Duration::from_secs(2));
            }
            if let Some(until) = state.copied_notice_until {
                if Instant::now() < until {
                    ui.label(RichText::new("Copied to clipboard").size(11.0).color(t.ok));
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                } else {
                    state.copied_notice_until = None;
                }
            }
        },
    );

    setting_row(
        ui,
        t,
        "Reset all settings",
        SourceTag::Local,
        "Deletes settings.json and restores all local settings to defaults.",
        |ui| {
            if !state.confirm_reset_all {
                if shell::themed_danger_button(ui, t, "Reset all settings", true).clicked() {
                    state.confirm_reset_all = true;
                }
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    if shell::themed_danger_button(ui, t, "Confirm reset", true).clicked() {
                        mctx.store.reset_all();
                        let def = mctx.store.get();
                        state.staged_surface_url = def.connection.surface_url.clone();
                        state.staged_host_url = def.connection.host_url.clone();
                        state.confirm_reset_all = false;
                        endpoints::configure(def.connection.endpoints());
                        effect.settings_changed = true;
                        effect.sidebar_changed = Some(def.layout.sidebar_collapsed);
                        effect.show_past_processes_changed = Some(def.display.show_past_processes);
                        effect.toast = Some("All local settings reset to defaults.".into());
                    }
                    if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
                        state.confirm_reset_all = false;
                    }
                });
            }
        },
    );
}

fn non_empty<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.trim().is_empty() {
        fallback
    } else {
        s
    }
}

fn open_settings_folder(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        if path.exists() {
            let _ = std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", path.display()))
                .spawn();
        } else if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
        }
    }
    // Finder (`open -R`) or the file manager (`xdg-open`) elsewhere (#790).
    #[cfg(not(target_os = "windows"))]
    {
        if path.exists() {
            let _ = crate::chat::popups::show_in_folder(path);
        } else if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
            let _ = crate::chat::popups::show_in_folder(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect};

    #[test]
    fn human_key_state_warns_unless_the_stack_trusts_this_key() {
        let own = "ab".repeat(32);
        assert!(!human_key_state(Ok(&own), Some(&own.to_uppercase())).1);
        let (line, warn) = human_key_state(Ok(&own), None);
        assert!(warn && line.contains("PETARD_HUMAN_PUBKEY"), "{line}");
        assert!(human_key_state(Ok(&own), Some(&"cd".repeat(32))).1);
        assert!(human_key_state(Err("no dir"), Some(&own)).1);
    }

    #[test]
    fn settings_frame_is_borderless_with_the_shared_header_at_every_width() {
        use crate::widgets::overlay_test as ot;
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        for width in ot::TIERS {
            let ctx = ot::context();
            let (mut store, _) = SettingsStore::open(None);
            let mut state = SettingsModalState::default();
            state.open_to(SettingsCategory::ALL[0].0, &store.get());
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(ot::input(width, 800.0), |ctx| {
                    let mut mctx = ModalContext {
                        t: &t,
                        snap: &snap,
                        ir_feed: &ir,
                        bus: &bus,
                        run_store: &run_store,
                        store: &mut store,
                    };
                    let _ = show_modal(ctx, &mut state, &mut mctx);
                }));
            }
            let out = out.unwrap();
            ot::assert_fits(&out, width, "Settings");
            assert!(
                ot::assert_borderless(&out, "Settings") >= 1,
                "modal shell at {width}"
            );
            assert!(
                ot::texts(&out).iter().any(|s| s == "Settings"),
                "shared header title at {width}"
            );
        }
    }

    #[test]
    fn host_mode_controller_posts_once_per_change_and_reverts_on_4xx() {
        let mut ctrl = HostModeController {
            displayed_mode: StepMode::SemanticStep,
            ..Default::default()
        };
        let mut calls: Vec<Value> = Vec::new();

        // Selecting the already-active mode posts nothing.
        let sent_same = ctrl.select_mode_with(
            StepMode::SemanticStep,
            StepMode::SemanticStep,
            "req-0".into(),
            |body| {
                calls.push(body);
                Ok((200, json!({"ok": true})))
            },
        );
        assert!(!sent_same);
        assert!(calls.is_empty());

        // Selecting a new mode posts once with fresh request_id.
        let sent_ok = ctrl.select_mode_with(
            StepMode::MutationGate,
            StepMode::SemanticStep,
            "req-1".into(),
            |body| {
                calls.push(body);
                Ok((200, json!({"ok": true})))
            },
        );
        assert!(sent_ok);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["mode"], "mutation_gate");
        assert_eq!(calls[0]["request_id"], "req-1");
        assert_eq!(ctrl.displayed_mode, StepMode::MutationGate);
        assert_eq!(ctrl.op, HostOpState::Applied);

        // On 4xx, controller reverts to host's value and records the error.
        let sent_err = ctrl.select_mode_with(
            StepMode::ToolStep,
            StepMode::MutationGate,
            "req-2".into(),
            |body| {
                calls.push(body);
                Ok((409, json!({"error": "run busy"})))
            },
        );
        assert!(sent_err);
        assert_eq!(calls.len(), 2);
        assert_ne!(calls[0]["request_id"], calls[1]["request_id"]);
        assert_eq!(ctrl.displayed_mode, StepMode::MutationGate);
        assert_eq!(ctrl.op, HostOpState::Error("HTTP 409: run busy".into()));
    }

    #[test]
    fn backdrop_click_closes_modal_but_interior_click_keeps_it_open() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let (mut store, _) = SettingsStore::open(None);
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Connection, &store.get());

        let run_frame =
            |events: Vec<Event>, state: &mut SettingsModalState, store: &mut SettingsStore| {
                let raw = RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    let mut mctx = ModalContext {
                        t: &t,
                        snap: &snap,
                        ir_feed: &ir,
                        bus: &bus,
                        run_store: &run_store,
                        store,
                    };
                    let _ = show_modal(ctx, state, &mut mctx);
                });
            };

        // Warmup frame so egui records modal bounds.
        run_frame(vec![], &mut state, &mut store);
        assert!(state.open);

        // Click inside centered modal (640, 400) -> stays open.
        let inside = Pos2::new(640.0, 400.0);
        run_frame(
            vec![
                Event::PointerMoved(inside),
                Event::PointerButton {
                    pos: inside,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut state,
            &mut store,
        );
        run_frame(
            vec![Event::PointerButton {
                pos: inside,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            &mut state,
            &mut store,
        );
        assert!(state.open, "click inside modal must not close it");

        // Click outside modal on backdrop (10, 10) -> closes modal.
        let outside = Pos2::new(10.0, 10.0);
        run_frame(
            vec![
                Event::PointerMoved(outside),
                Event::PointerButton {
                    pos: outside,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut state,
            &mut store,
        );
        run_frame(
            vec![Event::PointerButton {
                pos: outside,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            &mut state,
            &mut store,
        );
        assert!(!state.open, "backdrop click must close modal");
    }

    #[test]
    fn f22_projects_tab_renders_its_three_settings_and_resets() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let (mut store, _) = SettingsStore::open(None);
        store.update(|s| {
            s.projects.default_toolchain = "rust-stable".into();
            s.projects.reopen_last_on_startup = true;
        });
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Projects, &store.get());
        assert!(SettingsCategory::ALL
            .iter()
            .any(|(c, _, name)| *c == SettingsCategory::Projects && *name == "Projects"));
        let mut texts = Vec::new();
        for _ in 0..2 {
            let raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                let mut mctx = ModalContext {
                    t: &t,
                    snap: &snap,
                    ir_feed: &ir,
                    bus: &bus,
                    run_store: &run_store,
                    store: &mut store,
                };
                let _ = show_modal(ctx, &mut state, &mut mctx);
            });
            texts = out
                .shapes
                .iter()
                .filter_map(|cs| match &cs.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        for label in [
            "Default toolchain",
            "Reopen last project on startup",
            "Keep unsent composer drafts in Recents",
            "Rust",
            "Reset section to defaults",
        ] {
            assert!(texts.iter().any(|s| s == label), "{label} in {texts:?}");
        }
        assert_eq!(store.get().projects.default_toolchain, "rust-stable");
    }

    fn run_page_texts(store: &mut SettingsStore) -> Vec<String> {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Run, &store.get());
        let mut texts = Vec::new();
        for _ in 0..2 {
            let raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                let mut mctx = ModalContext {
                    t: &t,
                    snap: &snap,
                    ir_feed: &ir,
                    bus: &bus,
                    run_store: &run_store,
                    store,
                };
                let _ = show_modal(ctx, &mut state, &mut mctx);
            });
            texts = out
                .shapes
                .iter()
                .filter_map(|cs| match &cs.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        texts
    }

    #[test]
    fn run_page_shows_the_fix_loop_hard_break_toggle_as_a_host_setting() {
        let (mut store, _) = SettingsStore::open(None);
        let texts = run_page_texts(&mut store);
        for label in [
            "Hard break on fix-loop close",
            HARD_BREAK_DESCRIPTION,
            "Enabled",
        ] {
            assert!(texts.iter().any(|s| s == label), "{label} in {texts:?}");
        }
        assert!(HARD_BREAK_DESCRIPTION.is_ascii());
        assert!(HARD_BREAK_DESCRIPTION.starts_with("Off (default)"));
        assert!(
            texts.iter().filter(|s| *s == "Host").count() >= 3,
            "step mode, default step mode, and hard break are Host settings: {texts:?}"
        );
        assert!(
            !store.get().run.hard_break_on_fix_loop_close,
            "off by default"
        );
    }

    #[test]
    fn hard_break_toggle_saves_locally_and_marks_the_host_op_applying() {
        let (mut store, _) = SettingsStore::open(None);
        let op = Arc::new(Mutex::new(HostOpState::Idle));
        assert!(!select_hard_break(&mut store, false, &op), "already off");
        assert_eq!(*op.lock().unwrap(), HostOpState::Idle);

        assert!(select_hard_break(&mut store, true, &op));
        assert!(store.get().run.hard_break_on_fix_loop_close);
        assert_eq!(*op.lock().unwrap(), HostOpState::Applying);
        assert!(!select_hard_break(&mut store, true, &op), "no second post");

        assert!(select_hard_break(&mut store, false, &op));
        assert!(!store.get().run.hard_break_on_fix_loop_close);

        store.update(|s| s.run.hard_break_on_fix_loop_close = true);
        store.update(|s| s.run = RunSettings::default());
        assert!(
            !store.get().run.hard_break_on_fix_loop_close,
            "Reset section returns to Off; the status poller re-applies it to the host"
        );
    }

    fn projects_page_texts(size: Vec2) -> Vec<(String, usize, Rect)> {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let (mut store, _) = SettingsStore::open(None);
        store.update(|s| s.projects.default_toolchain = "rust-stable".into());
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Projects, &store.get());
        let mut texts = Vec::new();
        for _ in 0..3 {
            let raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                let mut mctx = ModalContext {
                    t: &t,
                    snap: &snap,
                    ir_feed: &ir,
                    bus: &bus,
                    run_store: &run_store,
                    store: &mut store,
                };
                let _ = show_modal(ctx, &mut state, &mut mctx);
            });
            texts = out
                .shapes
                .iter()
                .filter_map(|cs| match &cs.shape {
                    egui::Shape::Text(ts) => Some((
                        ts.galley.text().to_string(),
                        ts.galley.rows.len(),
                        Rect::from_min_size(ts.pos, ts.galley.size()),
                    )),
                    _ => None,
                })
                .collect();
        }
        texts
    }

    #[test]
    fn projects_page_tags_and_controls_do_not_overlap() {
        for size in [
            Vec2::new(1280.0, 800.0),
            Vec2::new(1024.0, 720.0),
            Vec2::new(760.0, 600.0),
        ] {
            let texts = projects_page_texts(size);
            let locals: Vec<_> = texts.iter().filter(|(s, ..)| s == "Local").collect();
            assert_eq!(locals.len(), 3, "{size:?}: {texts:?}");
            for (_, rows, _) in &locals {
                assert_eq!(*rows, 1, "{size:?}: Local tag wrapped");
            }
            let rust = texts.iter().filter(|(s, ..)| s == "Rust").count();
            assert_eq!(rust, 1, "{size:?}: toolchain shows once: {texts:?}");
            for (i, (a, _, ra)) in texts.iter().enumerate() {
                for (b, _, rb) in texts[i + 1..].iter().filter(|(b, ..)| b != a) {
                    assert!(
                        !ra.shrink(1.0).intersects(rb.shrink(1.0)),
                        "{size:?}: {a:?} {ra:?} overlaps {b:?} {rb:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn diagnostics_json_never_contains_token_keys() {
        let diag = build_diagnostics_json(
            &StatusSnapshot::default(),
            &IrFeedState::default(),
            &BusState::default(),
            &UiSettings::default(),
        );
        let serialized = serde_json::to_string(&diag).unwrap().to_ascii_lowercase();
        assert!(!serialized.contains("\"token\""));
        assert!(!serialized.contains("host_token"));
        assert!(!serialized.contains("api_key"));
        assert!(!serialized.contains("password"));
    }

    fn run_page_full_texts(
        store: &mut SettingsStore,
        state: &mut SettingsModalState,
    ) -> Vec<String> {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let mut texts = Vec::new();
        for _ in 0..2 {
            let raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 2400.0))),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut effect = SettingsModalEffect::default();
                    let mut mctx = ModalContext {
                        t: &t,
                        snap: &snap,
                        ir_feed: &ir,
                        bus: &bus,
                        run_store: &run_store,
                        store,
                    };
                    draw_run_page(ui, state, &mut mctx, &mut effect);
                });
            });
            texts = out
                .shapes
                .iter()
                .filter_map(|cs| match &cs.shape {
                    egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        texts
    }

    #[test]
    fn run_page_model_controls_hide_the_key_for_stub() {
        let (mut store, _) = SettingsStore::open(None);
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Run, &store.get());
        let texts = run_page_full_texts(&mut store, &mut state);
        for label in [
            "Provider",
            "Model",
            "Fast model",
            "Base URL",
            "Chat rounds",
            "Apply",
            "Test",
        ] {
            assert!(texts.iter().any(|s| s == label), "{label} in {texts:?}");
        }
        assert!(
            texts.iter().all(|s| s != "Save key"),
            "stub hides the key row: {texts:?}"
        );
        assert!(texts.iter().all(|s| !s.contains(".env")));
    }

    #[test]
    fn run_page_masks_the_key_draft_and_offers_save_for_a_live_provider() {
        let (mut store, _) = SettingsStore::open(None);
        store.update(|s| s.model.provider = "openai".into());
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Run, &store.get());
        state.key_draft = "sk-sentinel-do-not-leak".into();
        let texts = run_page_full_texts(&mut store, &mut state);
        assert!(texts.iter().any(|s| s == "Save key"), "{texts:?}");
        assert!(texts.iter().any(|s| s == "Clear key"), "{texts:?}");
        assert!(
            texts.iter().all(|s| !s.contains("sk-sentinel")),
            "the draft must stay masked: {texts:?}"
        );
        let saved = serde_json::to_string(&store.get()).unwrap();
        assert!(!saved.contains("sk-sentinel"));
        assert!(!saved.contains("api_key"));
    }

    #[test]
    fn run_page_keeps_one_key_per_provider_in_the_window_only() {
        let (mut store, _) = SettingsStore::open(None);
        store.update(|s| s.model.provider = "openai".into());
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Run, &store.get());
        state.staged_provider = "xai".into();
        state.key_draft = "sk-draft-sentinel".into();
        clear_draft_if_provider_changed(&mut state, "openai");
        assert!(state.key_draft.is_empty());
        {
            let mut keys = state.provider_keys.lock().expect("keys");
            assert!(keys.remember("openai", "sk-openai-sentinel"));
            assert!(keys.remember("xai", "sk-xai-sentinel"));
            assert!(keys.remember("openrouter", "sk-openrouter-sentinel"));
        }
        state.staged_provider = "openai".into();
        let texts = run_page_full_texts(&mut store, &mut state);
        assert!(texts.iter().any(|s| s == "Key set"), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|s| s == "In this window: openai, xai, openrouter"),
            "{texts:?}"
        );
        for secret in [
            "sk-openai-sentinel",
            "sk-xai-sentinel",
            "sk-openrouter-sentinel",
            "sk-draft-sentinel",
        ] {
            assert!(
                texts.iter().all(|s| !s.contains(secret)),
                "{secret} leaked into the page: {texts:?}"
            );
        }
        let saved = serde_json::to_string(&store.get()).unwrap();
        assert!(!saved.contains("sk-"));
        assert!(!saved.contains("api_key"));
        let dumped = format!("{:?}", state.provider_keys.lock().expect("keys"));
        assert!(!dumped.contains("sk-"), "{dumped}");
    }

    #[test]
    fn diagnostics_json_carries_the_memory_block() {
        let diag = build_diagnostics_json(
            &StatusSnapshot::default(),
            &IrFeedState::default(),
            &BusState::default(),
            &UiSettings::default(),
        );
        let mem = &diag["memory"];
        for key in [
            "tier",
            "center_w",
            "bytes_per_row",
            "drawer_placement",
            "cursor",
            "selection",
            "epoch_rendered",
            "pending_fetches",
            "cache_bytes",
            "frame_ms_p95",
            "settled",
        ] {
            assert!(mem.get(key).is_some(), "memory block missing {key}");
        }
    }

    fn collect_rect_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<&egui::epaint::RectShape> {
        fn walk<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::epaint::RectShape>) {
            match shape {
                egui::Shape::Rect(rs) => out.push(rs),
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    #[test]
    fn all_categories_fit_within_viewport_and_stack_vertically_at_wide_medium_and_narrow() {
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));

        // Wide (~720 modal), medium (~608 compact-rail modal), and narrow (360 stacked modal).
        let viewports = [
            (1280.0_f32, 800.0_f32),
            (640.0_f32, 700.0_f32),
            (392.0_f32, 700.0_f32),
        ];

        for (vp_w, vp_h) in viewports {
            for &(cat, _, cat_name) in SettingsCategory::ALL {
                let ctx = egui::Context::default();
                ctx.style_mut(|s| s.animation_time = 0.0);
                let (mut store, _) = SettingsStore::open(None);
                let mut state = SettingsModalState::default();
                state.open_to(cat, &store.get());

                let mut last_effect = SettingsModalEffect::default();
                let mut last_shapes = Vec::new();
                // Run 2 frames so egui's Modal settles its centered rect.
                for frame_idx in 0..2 {
                    let raw = RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(vp_w, vp_h))),
                        time: Some(frame_idx as f64),
                        ..Default::default()
                    };
                    let out = ctx.run(raw, |ctx| {
                        let mut mctx = ModalContext {
                            t: &t,
                            snap: &snap,
                            ir_feed: &ir,
                            bus: &bus,
                            run_store: &run_store,
                            store: &mut store,
                        };
                        last_effect = show_modal(ctx, &mut state, &mut mctx);
                    });
                    last_shapes = out.shapes;
                }

                let mrect = last_effect
                    .modal_rect
                    .unwrap_or_else(|| panic!("{cat_name}@{vp_w}x{vp_h} missing modal_rect"));
                let rrect = last_effect
                    .rail_rect
                    .unwrap_or_else(|| panic!("{cat_name}@{vp_w}x{vp_h} missing rail_rect"));
                let crect = last_effect
                    .content_rect
                    .unwrap_or_else(|| panic!("{cat_name}@{vp_w}x{vp_h} missing content_rect"));
                let rect_shapes = collect_rect_shapes(&last_shapes);

                assert!(
                    mrect.width() <= 760.0,
                    "{cat_name}@{vp_w}x{vp_h}: modal width {} exceeded 760 px",
                    mrect.width()
                );
                assert!(
                    mrect.width() <= vp_w,
                    "{cat_name}@{vp_w}x{vp_h}: modal width {} exceeded viewport {vp_w}",
                    mrect.width()
                );
                assert!(
                    mrect.left() >= -1.0 && mrect.right() <= vp_w + 1.0,
                    "{cat_name}@{vp_w}x{vp_h}: modal rect {mrect:?} clipped outside 0..{vp_w}"
                );
                assert!(
                    rrect.right() <= crect.left() + 2.0,
                    "{cat_name}@{vp_w}x{vp_h}: rail {rrect:?} overlapped content {crect:?}"
                );
                assert!(
                    crect.width() <= mrect.width(),
                    "{cat_name}@{vp_w}x{vp_h}: content pane {} wider than modal {}",
                    crect.width(),
                    mrect.width()
                );

                // Islands check 1: no harsh 1 px outer chrome border or 1 px hairline dividers.
                let has_hairline = rect_shapes.iter().any(|rs| {
                    let is_row_hairline = (rs.rect.height() - 1.0).abs() < 0.25
                        && rs.rect.width() > 80.0
                        && rs.rect.left() >= mrect.left() - 1.0
                        && rs.rect.right() <= mrect.right() + 1.0;
                    let is_rail_divider = (rs.rect.width() - 1.0).abs() < 0.25
                        && rs.rect.height() > 100.0
                        && rs.rect.left() >= mrect.left() - 1.0
                        && rs.rect.right() <= mrect.right() + 1.0;
                    is_row_hairline || is_rail_divider
                }) || last_shapes.iter().any(|cs| match &cs.shape {
                    egui::Shape::LineSegment { points, stroke } => {
                        (stroke.width - 1.0).abs() < 0.25
                            && (points[0].y - points[1].y).abs() < 0.5
                            && (points[1].x - points[0].x).abs() > 100.0
                    }
                    _ => false,
                });
                assert!(
                    !has_hairline,
                    "{cat_name}@{vp_w}x{vp_h}: Settings modal should not paint legacy 1 px hairline dividers"
                );

                // Islands check 2: recessed `#09090C` matte content island with ISLAND_RADIUS & zero stroke.
                let has_content_island = rect_shapes.iter().any(|rs| {
                    rs.fill == t.bg_island
                        && rs.stroke.width == 0.0
                        && rs.corner_radius == CornerRadius::same(shell::ISLAND_RADIUS)
                        && rs.rect.width() > 120.0
                        && rs.rect.height() > 120.0
                        && rs.rect.left() >= crect.left() - 2.0
                        && rs.rect.right() <= crect.right() + 2.0
                });
                assert!(
                    has_content_island,
                    "{cat_name}@{vp_w}x{vp_h}: expected recessed #09090C matte content island with ISLAND_RADIUS and zero stroke"
                );

                // Islands check 3: selected category rail pill uses borderless tonal fill `#231E4A`.
                let has_borderless_selected_rail = rect_shapes.iter().any(|rs| {
                    rs.fill == shell::CONTROL_SELECTED_BG
                        && rs.stroke.width == 0.0
                        && rs.rect.left() >= rrect.left() - 1.0
                        && rs.rect.right() <= rrect.right() + 1.0
                });
                assert!(
                    has_borderless_selected_rail,
                    "{cat_name}@{vp_w}x{vp_h}: expected borderless selected rail pill"
                );

                // Islands check 4: controls painted inside the content island stay within crect width.
                let clipped_control = rect_shapes.iter().find_map(|rs| {
                    if (rs.fill == shell::CONTROL_BG || rs.fill == t.purple)
                        && rs.rect.center().x >= crect.left()
                        && rs.rect.center().y >= crect.top()
                        && (rs.rect.left() < crect.left() - 2.0
                            || rs.rect.right() > crect.right() + 2.0)
                    {
                        Some(rs.rect)
                    } else {
                        None
                    }
                });
                assert!(
                    clipped_control.is_none(),
                    "{cat_name}@{vp_w}x{vp_h}: control rect {clipped_control:?} clipped outside content pane {crect:?}"
                );

                // Verify rows inside the content pane stack vertically (source tag chips inside
                // `crect` have strictly increasing `y`).
                let mut tag_ys: Vec<f32> = last_shapes
                    .iter()
                    .filter_map(|cs| match &cs.shape {
                        egui::Shape::Text(ts)
                            if matches!(ts.galley.text(), "Local" | "Host" | "Read-only")
                                && ts.pos.x >= crect.left() - 1.0
                                && ts.pos.x <= crect.right() + 1.0
                                && ts.pos.y >= crect.top() - 1.0
                                && ts.pos.y <= crect.bottom() + 1.0 =>
                        {
                            Some(ts.pos.y)
                        }
                        _ => None,
                    })
                    .collect();
                tag_ys.sort_by(|a, b| a.total_cmp(b));
                tag_ys.dedup_by(|a, b| (*a - *b).abs() < 1.0);
                if cat != SettingsCategory::Shortcuts {
                    assert!(
                        tag_ys.len() >= 2,
                        "{cat_name}@{vp_w}x{vp_h}: expected >=2 stacked setting rows, got tag ys {tag_ys:?}"
                    );
                    for pair in tag_ys.windows(2) {
                        assert!(
                            pair[1] > pair[0] + 16.0,
                            "{cat_name}@{vp_w}x{vp_h}: rows did not stack vertically: {tag_ys:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn islands_controls_render_with_obsidian_silk_tokens_and_zero_rest_borders() {
        let t = Tokens::default();
        let snap = StatusSnapshot::default();
        let ir = IrFeedState::default();
        let bus = BusState::default();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));

        // Layout page has segmented controls (`Sidebar`, `Start page`), toggles, and a secondary button.
        let ctx = egui::Context::default();
        ctx.style_mut(|s| s.animation_time = 0.0);
        let (mut store, _) = SettingsStore::open(None);
        let mut state = SettingsModalState::default();
        state.open_to(SettingsCategory::Layout, &store.get());

        let mut last_effect = SettingsModalEffect::default();
        let mut shapes = Vec::new();
        for frame_idx in 0..2 {
            let out = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    time: Some(frame_idx as f64),
                    ..Default::default()
                },
                |ctx| {
                    let mut mctx = ModalContext {
                        t: &t,
                        snap: &snap,
                        ir_feed: &ir,
                        bus: &bus,
                        run_store: &run_store,
                        store: &mut store,
                    };
                    last_effect = show_modal(ctx, &mut state, &mut mctx);
                },
            );
            shapes = out.shapes;
        }
        let crect = last_effect.content_rect.expect("content_rect");
        let rect_shapes = collect_rect_shapes(&shapes);
        let control_rects: Vec<_> = rect_shapes
            .iter()
            .copied()
            .filter(|rs| {
                rs.fill == shell::CONTROL_BG
                    && rs.rect.left() >= crect.left()
                    && rs.rect.right() <= crect.right()
            })
            .collect();
        assert!(
            control_rects.len() >= 3,
            "Layout page should render themed #11151E controls inside content island"
        );
        assert!(
            control_rects.iter().all(|rs| rs.stroke.width == 0.0),
            "themed controls must have zero border stroke at rest"
        );
        let selected_segment_pills = rect_shapes
            .iter()
            .filter(|rs| {
                rs.fill == shell::CONTROL_SELECTED_BG
                    && rs.stroke.width == 0.0
                    && rs.rect.left() >= crect.left()
                    && rs.rect.right() <= crect.right()
            })
            .count();
        assert!(
            selected_segment_pills >= 2,
            "Layout page should paint borderless #231E4A selected pills for Sidebar and Start page, got {selected_segment_pills}"
        );
    }
}
