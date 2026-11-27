// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard IDE native shell (R0): mockup chrome + host status ping + WS ops console.

mod brand;
mod bus;
mod icons;
mod theme;

use bus::{BusState, LogTone, OpRow};
use eframe::egui::{self, Align, Color32, CornerRadius, Frame, Layout, RichText, Sense, Stroke, TextureHandle, Ui, Vec2};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use theme::Tokens;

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
}

struct PetardApp {
    tokens: Tokens,
    logo: TextureHandle,
    nav: NavId,
    status: Arc<Mutex<StatusSnapshot>>,
    bus: Arc<Mutex<BusState>>,
    last_poll: Option<Instant>,
}

impl PetardApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let tokens = Tokens::default();
        egui_material_icons::initialize(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx, &tokens);
        let logo = brand::load_logo(&cc.egui_ctx);
        let status = Arc::new(Mutex::new(StatusSnapshot::default()));
        let bus = Arc::new(Mutex::new(BusState::default()));
        let host_up = Arc::new(Mutex::new(false));
        spawn_status_poller(Arc::clone(&status), Arc::clone(&host_up));
        bus::spawn_bus_poller(Arc::clone(&bus), host_up);
        Self {
            tokens,
            logo,
            nav: NavId::IrGraph,
            status,
            bus,
            last_poll: None,
        }
    }

    fn snapshot(&self) -> StatusSnapshot {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn bus_snapshot(&self) -> BusState {
        self.bus.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl eframe::App for PetardApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Keep console clocks / bus rows live without busy-looping.
        if self
            .last_poll
            .map(|t| t.elapsed() > Duration::from_millis(400))
            .unwrap_or(true)
        {
            self.last_poll = Some(Instant::now());
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let snap = self.snapshot();
        let bus = self.bus_snapshot();
        let t = &self.tokens;

        egui::TopBottomPanel::top("top_bar")
            .exact_height(52.0)
            .frame(Frame::NONE.fill(t.bg_deep).inner_margin(egui::Margin::symmetric(14, 8)))
            .show(ctx, |ui| {
                draw_title_bar(ui, t, &snap, &self.logo);
            });

        egui::TopBottomPanel::bottom("footer")
            .exact_height(56.0)
            .frame(Frame::NONE.fill(t.bg_panel).inner_margin(egui::Margin::symmetric(12, 8)))
            .show(ctx, |ui| {
                draw_footer(ui, t, &snap);
            });

        egui::SidePanel::left("nav")
            .exact_width(64.0)
            .resizable(false)
            .frame(Frame::NONE.fill(t.bg_panel).inner_margin(egui::Margin::symmetric(8, 10)))
            .show(ctx, |ui| {
                draw_nav(ui, t, &mut self.nav);
            });

        egui::SidePanel::right("review")
            .default_width(320.0)
            .width_range(260.0..=420.0)
            .frame(
                Frame::NONE
                    .fill(t.bg_panel)
                    .stroke(Stroke::new(1.0_f32, t.border))
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                draw_review_stub(ui, t);
            });

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(t.bg_deep).inner_margin(egui::Margin::same(10)))
            .show(ctx, |ui| {
                let avail = ui.available_size();
                let gap = 10.0;
                let graph_h = ((avail.y - gap) * 0.62).max(160.0);
                let console_h = (avail.y - gap - graph_h).max(120.0);

                Frame::NONE
                    .fill(t.bg_panel)
                    .stroke(Stroke::new(1.0_f32, t.purple.gamma_multiply(0.45)))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_min_height(graph_h);
                        ui.set_max_height(graph_h);
                        draw_ir_stub(ui, t, self.nav);
                    });

                ui.add_space(gap);

                Frame::NONE
                    .fill(t.bg_panel)
                    .stroke(Stroke::new(1.0_f32, t.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_min_height(console_h);
                        ui.set_max_height(console_h);
                        draw_console(ui, t, &bus);
                    });
            });
    }
}

fn draw_title_bar(ui: &mut Ui, t: &Tokens, snap: &StatusSnapshot, logo: &TextureHandle) {
    let bar_rect = ui.max_rect();
    const CTRL_W: f32 = 46.0 * 3.0;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.add(
            egui::Image::new(logo)
                .max_height(28.0)
                .maintain_aspect_ratio(true),
        );
        ui.label(
            RichText::new("Petard IDE")
                .size(18.0)
                .strong()
                .color(t.ink),
        );

        ui.add_space(18.0);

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

    // Drag / double-click maximize on the header, excluding the control cluster.
    let drag_rect = egui::Rect::from_min_max(
        bar_rect.left_top(),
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

fn draw_nav(ui: &mut Ui, t: &Tokens, nav: &mut NavId) {
    ui.vertical_centered(|ui| {
        for &(id, glyph, tip) in icons::NAV {
            let selected = *nav == id;
            let fill = if selected {
                t.purple.gamma_multiply(0.35)
            } else {
                Color32::TRANSPARENT
            };
            let stroke = if selected {
                Stroke::new(1.0_f32, t.purple)
            } else {
                Stroke::NONE
            };
            let (rect, response) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::click());
            if ui.is_rect_visible(rect) {
                ui.painter()
                    .rect(rect, CornerRadius::same(10), fill, stroke, egui::StrokeKind::Inside);
                icons::paint_nav_glyph(
                    ui,
                    rect.center(),
                    glyph,
                    if selected { t.ink } else { t.muted },
                );
            }
            if response.clicked() {
                *nav = id;
            }
            response.on_hover_text(tip);
            ui.add_space(8.0);
        }
        ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
            ui.add_space(4.0);
            ui.label(icons::glyph(icons::SETTINGS, 18.0, t.muted))
                .on_hover_text("Settings (stub)");
        });
    });
}

fn draw_ir_stub(ui: &mut Ui, t: &Tokens, nav: NavId) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(match nav {
                NavId::IrGraph => "SEMANTIC IR GRAPH",
                NavId::Memory => "MEMORY (stub)",
                NavId::Facts => "FACTS (stub)",
                NavId::Agents => "AGENTS (stub)",
            })
            .strong()
            .color(t.ink)
            .size(13.0),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new("Data Flow").color(t.purple).size(11.0));
            ui.label(RichText::new("·").color(t.muted));
            ui.label(RichText::new("Memory Flow").color(t.cyan).size(11.0));
        });
    });
    ui.add_space(8.0);
    Frame::NONE
        .fill(t.bg_elevated)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_height(ui.available_height() - 28.0);
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(
                        "R0 stub — IR node graph lands in R3\n\
                         Source: /companion + /review/ir.json",
                    )
                    .color(t.muted)
                    .size(14.0),
                );
            });
        });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        icons::status_dot(ui, t.ok);
        ui.label(RichText::new("Graph idle (no live IR wired yet)").color(t.muted).size(11.0));
    });
}

fn draw_console(ui: &mut Ui, t: &Tokens, bus: &BusState) {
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
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let right = if bus.connected {
                format!("WS :7410 · {} ops", bus.ops.len())
            } else if let Some(err) = &bus.last_error {
                format!("WS error: {err}")
            } else if let Some(note) = &bus.stub_note {
                note.clone()
            } else {
                "WS disconnected".into()
            };
            ui.label(RichText::new(right).color(t.muted).size(12.0));
        });
    });
    ui.add_space(6.0);

    let avail_h = ui.available_height();
    let log_h = (avail_h * 0.28).clamp(56.0, 110.0);
    let board_h = (avail_h - log_h - 6.0).max(80.0);

    // Airport-board op strips - full width, fills panel.
    Frame::NONE
        .fill(t.bg_deep)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::ZERO)
        .show(ui, |ui| {
            ui.set_min_height(board_h);
            ui.set_max_height(board_h);
            ui.set_min_width(ui.available_width());

            let cols = board_cols(ui.available_width());
            draw_board_header(ui, t, &cols);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .id_salt("debugger_ops_board")
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let real: Vec<&OpRow> = bus
                        .ops
                        .iter()
                        .filter(|r| !r.op_id.starts_with("stub-"))
                        .collect();
                    if real.is_empty() && bus.ops.is_empty() {
                        draw_board_empty(ui, t, bus);
                    } else if real.is_empty() {
                        for row in &bus.ops {
                            draw_op_strip(ui, t, row, &cols);
                        }
                    } else {
                        for row in real {
                            draw_op_strip(ui, t, row, &cols);
                        }
                    }
                });
        });

    ui.add_space(6.0);

    // Mockup-style log lines under the board.
    Frame::NONE
        .fill(t.bg_deep)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_height(log_h);
            ui.set_max_height(log_h);
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .id_salt("debugger_log_lines")
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    for line in &bus.logs {
                        let color = match line.tone {
                            LogTone::Ink => t.ink,
                            LogTone::Muted => t.muted,
                            LogTone::Ok => t.ok,
                            LogTone::Danger => t.danger,
                            LogTone::Cyan => t.cyan,
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&line.ts)
                                    .color(t.muted)
                                    .monospace()
                                    .size(11.0),
                            );
                            ui.label(
                                RichText::new(&line.tag)
                                    .color(t.cyan)
                                    .monospace()
                                    .size(11.0),
                            );
                            ui.label(
                                RichText::new(&line.message)
                                    .color(color)
                                    .monospace()
                                    .size(11.0),
                            );
                        });
                    }
                });
        });
}

struct BoardCols {
    op: f32,
    tool: f32,
    route: f32,
    dur: f32,
    press: f32,
    status: f32,
}

fn board_cols(total: f32) -> BoardCols {
    // Mirror HTML board: 7rem 8rem minmax(0,1fr) 6.5rem 7rem 6rem.
    let fixed = 72.0 + 96.0 + 78.0 + 84.0 + 72.0;
    let gap = 10.0 * 5.0;
    let route = (total - fixed - gap - 16.0).max(120.0);
    BoardCols {
        op: 72.0,
        tool: 96.0,
        route,
        dur: 78.0,
        press: 84.0,
        status: 72.0,
    }
}

fn draw_board_header(ui: &mut Ui, t: &Tokens, cols: &BoardCols) {
    let w = ui.available_width();
    Frame::NONE
        .fill(Color32::from_black_alpha(56))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                header_cell(ui, t, "op", cols.op);
                header_cell(ui, t, "tool", cols.tool);
                header_cell(ui, t, "route", cols.route);
                header_cell(ui, t, "dur", cols.dur);
                header_cell(ui, t, "press", cols.press);
                header_cell(ui, t, "status", cols.status);
            });
        });
    ui.painter().hline(
        ui.max_rect().x_range(),
        ui.cursor().top(),
        Stroke::new(1.0_f32, t.border),
    );
}

fn draw_board_empty(ui: &mut Ui, t: &Tokens, bus: &BusState) {
    let msg = if bus.connected && bus.snapshot_seen {
        "No ops on surface yet - board is live and idle."
    } else if bus.connected {
        "WS connected - waiting for first snapshot..."
    } else if let Some(err) = &bus.last_error {
        err.as_str()
    } else {
        "Offline - start surface (:7410) for live op strips."
    };
    ui.add_space(18.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(msg).color(t.muted).size(12.0));
    });
}

fn header_cell(ui: &mut Ui, t: &Tokens, label: &str, width: f32) {
    ui.add_sized(
        Vec2::new(width, 14.0),
        egui::Label::new(
            RichText::new(label)
                .color(t.muted)
                .size(10.0)
                .strong()
                .extra_letter_spacing(1.2),
        ),
    );
}

fn draw_op_strip(ui: &mut Ui, t: &Tokens, row: &OpRow, cols: &BoardCols) {
    let w = ui.available_width();
    let bg = if row.status == "in-flight" {
        t.amber.gamma_multiply(0.12)
    } else {
        Color32::TRANSPARENT
    };
    Frame::NONE
        .fill(bg)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                strip_cell(
                    ui,
                    RichText::new(&row.op_id)
                        .monospace()
                        .size(12.0)
                        .color(t.amber),
                    cols.op,
                );

                ui.allocate_ui_with_layout(
                    Vec2::new(cols.tool, 28.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.label(
                            RichText::new(&row.tool)
                                .monospace()
                                .size(12.0)
                                .color(t.ink),
                        );
                        if let Some(pid) = row.target_pid {
                            ui.label(
                                RichText::new(format!("pid {pid}"))
                                    .monospace()
                                    .size(10.0)
                                    .color(t.muted),
                            );
                        }
                    },
                );

                let route = if row.args_summary.is_empty() {
                    "-"
                } else {
                    row.args_summary.as_str()
                };
                strip_cell(
                    ui,
                    RichText::new(route)
                        .monospace()
                        .size(11.0)
                        .color(t.muted),
                    cols.route,
                );
                strip_cell(
                    ui,
                    RichText::new(bus::fmt_ms(bus::elapsed_or_duration(row)))
                        .monospace()
                        .size(12.0)
                        .color(t.amber),
                    cols.dur,
                );

                let press = row.press.as_deref().unwrap_or("-");
                ui.allocate_ui_with_layout(
                    Vec2::new(cols.press, 22.0),
                    Layout::left_to_right(Align::Center),
                    |ui| match press {
                        "pressed" => {
                            press_chip(ui, "PRESSED", t.amber, Color32::from_rgb(0x0A, 0x10, 0x17))
                        }
                        "released" => {
                            press_chip(ui, "RELEASED", t.cyan, Color32::from_rgb(0x04, 0x15, 0x12))
                        }
                        _ => {
                            ui.label(RichText::new("-").monospace().size(11.0).color(t.muted));
                        }
                    },
                );

                let status_color = match row.status.as_str() {
                    "in-flight" | "live" => t.amber,
                    "done" => t.ok,
                    "error" | "failed" => t.danger,
                    "stopped" | "signaled" => t.amber,
                    "pending" => t.muted,
                    _ => t.ink,
                };
                let status_label = if let Some(stop) = &row.stop_kind {
                    format!("{} · {stop}", row.status.to_uppercase())
                } else {
                    row.status.to_uppercase()
                };
                strip_cell(
                    ui,
                    RichText::new(status_label)
                        .monospace()
                        .size(11.0)
                        .color(status_color),
                    cols.status,
                );
            });
        });
    ui.painter().hline(
        ui.max_rect().x_range(),
        ui.cursor().top(),
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.85)),
    );
}

fn press_chip(ui: &mut Ui, label: &str, fill: Color32, ink: Color32) {
    Frame::NONE
        .fill(fill)
        .corner_radius(CornerRadius::same(2))
        .inner_margin(egui::Margin::symmetric(6, 3))
        .show(ui, |ui| {
            ui.label(
                RichText::new(label)
                    .monospace()
                    .size(10.0)
                    .strong()
                    .color(ink)
                    .extra_letter_spacing(0.8),
            );
        });
}

fn strip_cell(ui: &mut Ui, text: RichText, width: f32) {
    ui.add_sized(Vec2::new(width, 18.0), egui::Label::new(text).truncate());
}

fn draw_review_stub(ui: &mut Ui, t: &Tokens) {
    ui.label(
        RichText::new("HUMAN REVIEW")
            .strong()
            .color(t.ink)
            .size(13.0),
    );
    ui.label(RichText::new("Projected C Source").color(t.muted).size(12.0));
    ui.add_space(8.0);
    Frame::NONE
        .fill(t.bg_deep)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_height(220.0);
            ui.label(
                RichText::new("-  // awaiting projection\n+  // R2 loads DIFF.*.patch\n+  // Approve/Reject API TBD")
                    .monospace()
                    .color(t.muted)
                    .size(12.0),
            );
        });
    ui.add_space(10.0);
    Frame::NONE
        .fill(t.bg_elevated)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.label(
                RichText::new(
                    "Agent will propose a projection from IR semantics. Approve/Reject wires in R2.",
                )
                .color(t.muted)
                .size(12.0),
            );
        });
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        let reject = egui::Button::new(
            RichText::new(format!("{}  Reject", icons::REJECT))
                .size(14.0)
                .color(t.ink),
        )
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, t.danger.gamma_multiply(0.7)))
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(110.0, 36.0));
        let approve = egui::Button::new(
            RichText::new(format!("{}  Approve", icons::APPROVE))
                .size(14.0)
                .color(Color32::WHITE),
        )
        .fill(t.purple_deep)
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(120.0, 36.0));
        ui.add_enabled(false, reject);
        ui.add_enabled(false, approve);
    });
}

fn draw_footer(ui: &mut Ui, t: &Tokens, snap: &StatusSnapshot) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for &(glyph, tip) in icons::TRANSPORT {
            if ui
                .add(
                    egui::Button::new(icons::glyph(glyph, 16.0, t.ink))
                        .fill(t.bg_elevated)
                        .corner_radius(CornerRadius::same(6))
                        .min_size(Vec2::splat(32.0)),
                )
                .on_hover_text(tip)
                .clicked()
            {
                // R1 wires semantic step / host stop.
            }
        }

        ui.add_space(8.0);
        ui.label(RichText::new("Step Mode").color(t.muted).size(12.0));
        ui.label(
            RichText::new(" Semantic Step ")
                .color(t.ink)
                .size(12.0)
                .background_color(t.bg_elevated),
        );

        let (agent_label, agent_color) = match &snap.host {
            Some(h) if h.status == "running" => ("Agent Status: Running", t.ok),
            Some(h) if !h.status.is_empty() => ("Agent Status: Idle", t.muted),
            _ => ("Agent Status: Offline", t.danger),
        };
        ui.add_space(12.0);
        icons::status_dot(ui, agent_color);
        ui.label(RichText::new(agent_label).color(t.ink).size(12.0));
        ui.label(RichText::new("Step: - / -").color(t.muted).size(12.0));

        let bar_w = (ui.available_width() - 140.0).clamp(80.0, 420.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 8.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), t.bg_elevated);
        let fill = rect.with_max_x(rect.left() + rect.width() * 0.08);
        ui.painter()
            .rect_filled(fill, CornerRadius::same(4), t.purple);

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let stop = egui::Button::new(
                RichText::new(format!("{}  Stop Session", icons::STOP))
                    .size(14.0)
                    .color(t.ink),
            )
            .fill(t.bg_elevated)
            .stroke(Stroke::new(1.0_f32, t.danger))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(130.0, 34.0));
            ui.add_enabled(false, stop).on_hover_text("R1: POST /api/host/stop");
        });
    });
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

fn spawn_status_poller(slot: Arc<Mutex<StatusSnapshot>>, host_up: Arc<Mutex<bool>>) {
    std::thread::Builder::new()
        .name("petard-status-ping".into())
        .spawn(move || loop {
            let next = ping_host();
            let up = next.error.is_none() && next.host.is_some();
            if let Ok(mut g) = host_up.lock() {
                *g = up;
            }
            if let Ok(mut g) = slot.lock() {
                *g = next;
            }
            std::thread::sleep(Duration::from_secs(2));
        })
        .ok();
}

fn ping_host() -> StatusSnapshot {
    let endpoints = [
        ("surface :7410", "http://127.0.0.1:7410/api/host/status"),
        ("host :7420", "http://127.0.0.1:7420/status"),
    ];
    for (source, url) in endpoints {
        match ureq::get(url).timeout(Duration::from_millis(800)).call() {
            Ok(resp) => match resp.into_json::<HostStatus>() {
                Ok(host) => {
                    return StatusSnapshot {
                        source: source.into(),
                        host: Some(host),
                        error: None,
                    };
                }
                Err(e) => {
                    return StatusSnapshot {
                        source: source.into(),
                        host: None,
                        error: Some(format!("bad json: {e}")),
                    };
                }
            },
            Err(_) => continue,
        }
    }
    StatusSnapshot {
        source: String::new(),
        host: None,
        error: Some("unreachable (:7410 / :7420)".into()),
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([960.0, 640.0])
            .with_title("Petard IDE")
            .with_decorations(false)
            .with_icon(brand::window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "Petard IDE",
        options,
        Box::new(|cc| Ok(Box::new(PetardApp::new(cc)))),
    )
}
