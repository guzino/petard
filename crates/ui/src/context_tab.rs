// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The Context tab of the side dock (#266): what fills the model's context window on the
//! next request (`GET /api/host/context`), how close the chat is to auto-summarize, and a
//! way to compact it.

use crate::chat::palette;
use crate::shell::{self, DropdownOption};
use crate::theme::Tokens;
use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Layout, RichText, Sense, Ui, Vec2};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often an open Context tab asks the host again.
const REFRESH: Duration = Duration::from_secs(3);
/// Share of the auto-summarize limit at which the rail shows an amber dot.
pub const NEAR_LIMIT_PERCENT: u64 = 85;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct AutoSummarize {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub percent: u8,
    #[serde(default)]
    pub limit_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Row {
    pub id: String,
    pub label: String,
    /// Estimated tokens; the calibration row can be negative.
    pub tokens: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Tool {
    pub name: String,
    pub provider: String,
    pub tokens: u64,
}

/// `GET /context`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ContextView {
    #[serde(default)]
    pub window_tokens: u64,
    #[serde(default)]
    pub used_tokens: u64,
    #[serde(default)]
    pub measured: bool,
    #[serde(default)]
    pub auto_summarize: AutoSummarize,
    #[serde(default)]
    pub until_auto_summarize: Option<u64>,
    #[serde(default)]
    pub rows: Vec<Row>,
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub detached_tools: Vec<Tool>,
}

impl ContextView {
    /// The used share of the auto-summarize limit, in percent, when it is on.
    pub fn limit_percent(&self) -> Option<u64> {
        let limit = self.auto_summarize.limit_tokens.filter(|l| *l > 0)?;
        self.auto_summarize
            .enabled
            .then(|| self.used_tokens.saturating_mul(100) / limit)
    }
}

type Slot = Arc<Mutex<Option<Result<ContextView, String>>>>;

/// What the Context tab asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextAction {
    /// Summarize older messages now, keeping the last turns as they are.
    Compact,
    SetAutoSummarize {
        enabled: bool,
        percent: u8,
    },
}

#[derive(Debug, Default)]
pub struct ContextTabState {
    pub view: Option<ContextView>,
    pub error: Option<String>,
    slot: Slot,
    inflight: bool,
    fetched_at: Option<Instant>,
    tools_open: bool,
    /// `(used tokens, auto-summarize limit)` from the host status every frame, so the
    /// near-limit dot is live while the tab is hidden.
    live: Option<(u64, Option<u64>)>,
    /// Why Compact session can't run now (nothing to compact, a turn or a summarize is
    /// running); `None` when it can.
    compact_blocked: Option<&'static str>,
    /// The last summarize error already sent to the bottom bar.
    compact_error: Option<String>,
}

impl ContextTabState {
    /// Takes a finished fetch and, while the tab shows, asks again every [`REFRESH`].
    pub fn poll(&mut self, ctx: &egui::Context, visible: bool) {
        if let Some(res) = self.slot.lock().ok().and_then(|mut g| g.take()) {
            self.inflight = false;
            match res {
                Ok(v) => {
                    self.view = Some(v);
                    self.error = None;
                }
                Err(e) => {
                    // Without a project the old numbers describe nothing.
                    if e.contains("no_project") {
                        self.view = None;
                    }
                    self.error = Some(e);
                }
            }
        }
        if !visible || self.inflight || self.fetched_at.is_some_and(|t| t.elapsed() < REFRESH) {
            if visible {
                ctx.request_repaint_after(REFRESH);
            }
            return;
        }
        self.inflight = true;
        self.fetched_at = Some(Instant::now());
        let slot = Arc::clone(&self.slot);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-context".into())
            .spawn(move || {
                let res = crate::transport::get_context().and_then(|v| {
                    if v.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
                        return Err(match v.get("error").and_then(serde_json::Value::as_str) {
                            Some("no_project") => "Open a project to see its context.".into(),
                            Some(e) => e.to_string(),
                            None => "the host refused".into(),
                        });
                    }
                    serde_json::from_value(v).map_err(|e| e.to_string())
                });
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    /// Asks the host again on the next poll (after a setting changed).
    pub fn refresh_soon(&mut self) {
        self.fetched_at = None;
    }

    /// The host status's request size and auto-summarize limit, as the composer meter
    /// shows them.
    pub fn set_live(&mut self, live: Option<(u64, Option<u64>)>) {
        self.live = live;
    }

    /// Whether Compact session can run now, from the chat. Returns the summarize error the
    /// first time it is seen, for the bottom bar.
    pub fn set_compact(
        &mut self,
        blocked: Option<&'static str>,
        error: Option<String>,
    ) -> Option<String> {
        self.compact_blocked = blocked;
        if error == self.compact_error {
            return None;
        }
        self.compact_error = error.clone();
        error
    }

    /// The rail's attention dot: at [`NEAR_LIMIT_PERCENT`] of the auto-summarize limit. Reads
    /// the live status, so it shows without opening the tab and clears after a summarize;
    /// the last fetched view stands in only without a status.
    pub fn near_limit(&self) -> bool {
        let pct = match self.live {
            Some((used, limit)) => limit
                .filter(|l| *l > 0)
                .map(|l| used.saturating_mul(100) / l),
            None => self.view.as_ref().and_then(ContextView::limit_percent),
        };
        pct.is_some_and(|p| p >= NEAR_LIMIT_PERCENT)
    }
}

/// `651.3K` style.
pub fn compact(n: u64) -> String {
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{}M", m.round())
        } else {
            format!("{m:.1}M")
        }
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// One decimal: `12.5%`.
fn percent(part: i64, whole: u64) -> String {
    if whole == 0 {
        return "-".into();
    }
    format!("{:.1}%", part as f64 * 100.0 / whole as f64)
}

/// The chip colour of a breakdown row.
fn row_color(id: &str) -> Color32 {
    match id {
        "messages" => palette::VIOLET_TEXT,
        "summary" => palette::VIOLET_TEXT.gamma_multiply(0.6),
        "system" => palette::TEAL_TEXT,
        "host_tools" => palette::AMBER_TEXT,
        "control_tools" => palette::AMBER_TEXT.gamma_multiply(0.6),
        "facts" => palette::GREEN_TEXT,
        "context_pack" => palette::ROSE_TEXT,
        "context_index" => palette::ROSE_TEXT.gamma_multiply(0.6),
        "constraints" => palette::TEXT_SECONDARY,
        _ => palette::TEXT_MUTED,
    }
}

/// The Context tab body.
pub fn show(ui: &mut Ui, t: &Tokens, state: &mut ContextTabState) -> Option<ContextAction> {
    let mut action = None;
    let Some(v) = state.view.clone() else {
        let msg = state.error.clone().unwrap_or_else(|| "Loading...".into());
        ui.label(RichText::new(msg).size(12.5).color(t.muted));
        return None;
    };
    let w = ui.available_width();
    ui.spacing_mut().item_spacing.y = 8.0;

    // 1. Usage header and stacked bar.
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "{} used",
                percent(v.used_tokens as i64, v.window_tokens)
            ))
            .size(15.0)
            .strong()
            .color(t.ink),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!(
                    "{} / {}",
                    compact(v.used_tokens),
                    compact(v.window_tokens)
                ))
                .font(FontId::monospace(11.5))
                .color(t.muted),
            );
        });
    });
    let (bar, _) = ui.allocate_exact_size(Vec2::new(w, 8.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(bar, CornerRadius::same(3), palette::RING_TRACK);
    if v.window_tokens > 0 {
        let mut x = bar.left();
        for r in v.rows.iter().filter(|r| r.tokens > 0) {
            let seg = bar.width() * r.tokens as f32 / v.window_tokens as f32;
            let right = (x + seg).min(bar.right());
            if right > x {
                p.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(x, bar.top()),
                        egui::pos2(right, bar.bottom()),
                    ),
                    CornerRadius::ZERO,
                    row_color(&r.id),
                );
            }
            x = right;
        }
        if let Some(limit) = v
            .auto_summarize
            .limit_tokens
            .filter(|_| v.auto_summarize.enabled)
        {
            let lx = bar.left() + bar.width() * (limit as f32 / v.window_tokens as f32).min(1.0);
            p.line_segment(
                [
                    egui::pos2(lx, bar.top() - 2.0),
                    egui::pos2(lx, bar.bottom() + 2.0),
                ],
                egui::Stroke::new(1.5_f32, palette::AMBER_TEXT),
            );
        }
    }
    if !v.measured {
        ui.label(
            RichText::new("Estimated: no request measured yet in this chat.")
                .size(11.5)
                .color(t.muted),
        );
    }

    // 2. Auto-summarize threshold.
    ui.horizontal(|ui| {
        ui.label(RichText::new("Auto-summarize").size(12.5).color(t.ink));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let mut values: Vec<String> = vec!["off".into()];
            values.extend(
                (crate::settings::AUTO_SUMMARIZE_MIN_PERCENT
                    ..=crate::settings::AUTO_SUMMARIZE_MAX_PERCENT)
                    .step_by(5)
                    .map(|p| p.to_string()),
            );
            let current = if v.auto_summarize.enabled {
                v.auto_summarize.percent.to_string()
            } else {
                "off".into()
            };
            if !values.contains(&current) {
                values.push(current.clone());
            }
            let labels: Vec<String> = values
                .iter()
                .map(|s| {
                    if s == "off" {
                        "Off".into()
                    } else {
                        format!("{s}%")
                    }
                })
                .collect();
            let options: Vec<DropdownOption<'_>> = values
                .iter()
                .zip(&labels)
                .map(|(v, l)| DropdownOption::new(v, l))
                .collect();
            let mut selected = current.clone();
            if shell::themed_dropdown(
                ui,
                t,
                "context_auto_summarize",
                &mut selected,
                &options,
                96.0,
            )
            .changed
                && selected != current
            {
                action = Some(match selected.parse::<u8>() {
                    Ok(pct) => ContextAction::SetAutoSummarize {
                        enabled: true,
                        percent: pct,
                    },
                    Err(_) => ContextAction::SetAutoSummarize {
                        enabled: false,
                        percent: v.auto_summarize.percent,
                    },
                });
            }
        });
    });
    ui.label(
        RichText::new("A lower value summarizes older messages sooner.")
            .size(11.5)
            .color(t.muted),
    );
    ui.add_space(8.0);

    // 3. Breakdown.
    for r in &v.rows {
        if r.tokens == 0 && r.id != "messages" {
            continue;
        }
        breakdown_row(ui, t, row_color(&r.id), &r.label, r.tokens, v.window_tokens);
    }

    // 4 and 5. Tools.
    if !v.tools.is_empty() || !v.detached_tools.is_empty() {
        let label = format!("Tools ({})", v.tools.len());
        if shell::themed_disclosure(ui, t, &label, state.tools_open).clicked() {
            state.tools_open = !state.tools_open;
        }
        if state.tools_open {
            for (provider, title) in [("host", "Host"), ("control", "Control MCP")] {
                let list: Vec<&Tool> = v.tools.iter().filter(|x| x.provider == provider).collect();
                if list.is_empty() {
                    continue;
                }
                ui.label(RichText::new(title).size(11.5).color(t.muted));
                for tool in list {
                    tool_row(ui, t, &tool.name, Some(tool.tokens));
                }
            }
            if !v.detached_tools.is_empty() {
                ui.label(
                    RichText::new("Detached in Facts (not sent)")
                        .size(11.5)
                        .color(t.muted),
                );
                for tool in &v.detached_tools {
                    tool_row(ui, t, &tool.name, None);
                }
            }
        }
    }
    ui.add_space(8.0);

    // 6. Footer.
    ui.horizontal(|ui| {
        let until = match (v.auto_summarize.enabled, v.until_auto_summarize) {
            (true, Some(n)) => format!("{} until auto-summarize", compact(n)),
            _ => "Auto-summarize is off".into(),
        };
        ui.label(RichText::new(until).size(12.0).color(t.muted));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let ready = state.compact_blocked.is_none();
            let resp = shell::themed_secondary_button(ui, t, "Compact session", ready);
            let resp = match state.compact_blocked {
                Some(why) => resp.on_disabled_hover_text(why),
                None => resp.on_hover_text(
                    "Summarize older messages now. The last 2 turns stay as they are.",
                ),
            };
            if ready && resp.clicked() {
                action = Some(ContextAction::Compact);
            }
        });
    });
    action
}

fn breakdown_row(ui: &mut Ui, t: &Tokens, color: Color32, label: &str, tokens: i64, window: u64) {
    ui.horizontal(|ui| {
        let (chip, _) = ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
        ui.painter().rect_filled(chip, CornerRadius::same(2), color);
        ui.label(RichText::new(label).size(12.5).color(t.ink));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_sized(
                Vec2::new(52.0, 16.0),
                egui::Label::new(
                    RichText::new(percent(tokens, window))
                        .font(FontId::monospace(11.0))
                        .color(t.muted),
                ),
            );
            let n = if tokens < 0 {
                format!("-{}", compact(tokens.unsigned_abs()))
            } else {
                compact(tokens as u64)
            };
            ui.label(RichText::new(n).font(FontId::monospace(11.5)).color(t.ink));
        });
    });
}

fn tool_row(ui: &mut Ui, t: &Tokens, name: &str, tokens: Option<u64>) {
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(
            RichText::new(name)
                .font(FontId::monospace(11.5))
                .color(t.ink),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let n = tokens.map_or_else(|| "-".to_string(), compact);
            ui.label(
                RichText::new(n)
                    .font(FontId::monospace(11.0))
                    .color(t.muted),
            );
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ContextView {
        serde_json::from_value(serde_json::json!({
            "ok": true,
            "window_tokens": 1_000_000,
            "used_tokens": 651_300,
            "estimated_tokens": 650_000,
            "measured": true,
            "auto_summarize": { "enabled": true, "percent": 80, "limit_tokens": 700_000 },
            "until_auto_summarize": 48_700,
            "rows": [
                { "id": "messages", "label": "Messages", "chars": 2_000_000, "tokens": 500_000 },
                { "id": "system", "label": "System prompt", "chars": 6_000, "tokens": 1_500 },
                { "id": "host_tools", "label": "Host tools", "chars": 600_000, "tokens": 148_500 },
                { "id": "facts", "label": "Facts", "chars": 0, "tokens": 0 },
                { "id": "calibration", "label": "Calibration", "chars": null, "tokens": 1_300 }
            ],
            "tools": [
                { "name": "workspace_read", "provider": "host", "chars": 600, "tokens": 150 },
                { "name": "read_memory", "provider": "control", "chars": 120, "tokens": 30 }
            ],
            "detached_tools": [
                { "name": "web_fetch", "provider": "host", "chars": 680, "tokens": 170 }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn compact_counts_and_the_near_limit_dot() {
        assert_eq!(compact(651_300), "651.3K");
        assert_eq!(compact(1_000_000), "1M");
        assert_eq!(compact(1_250_000), "1.2M");
        assert_eq!(compact(840), "840");
        let mut s = ContextTabState {
            view: Some(sample()),
            ..Default::default()
        };
        assert_eq!(s.view.as_ref().unwrap().limit_percent(), Some(93));
        assert!(s.near_limit(), "651.3K of a 700K limit");
        s.view.as_mut().unwrap().used_tokens = 500_000;
        assert!(!s.near_limit());
        s.view.as_mut().unwrap().auto_summarize.enabled = false;
        assert_eq!(s.view.as_ref().unwrap().limit_percent(), None);

        // The live status wins over the cached view: a hidden tab still lights the dot, and a
        // summarize clears it without a refetch.
        s.set_live(Some((NEAR_LIMIT_PERCENT * 1_000, Some(100_000))));
        assert!(s.near_limit(), "exactly at the threshold");
        s.set_live(Some((NEAR_LIMIT_PERCENT * 1_000 - 1, Some(100_000))));
        assert!(!s.near_limit(), "just under it");
        s.view.as_mut().unwrap().auto_summarize.enabled = true;
        s.view.as_mut().unwrap().used_tokens = 690_000;
        s.set_live(Some((10_000, Some(700_000))));
        assert!(
            !s.near_limit(),
            "a stale near-limit view does not keep the dot"
        );
        s.set_live(Some((90_000, None)));
        assert!(!s.near_limit(), "auto-summarize off");
        let hidden = ContextTabState {
            live: Some((680_000, Some(700_000))),
            ..Default::default()
        };
        assert!(hidden.near_limit(), "never opened, still near the limit");
    }

    /// Compact session acts only when a summarize would do something, and says why not.
    #[test]
    fn compact_button_is_disabled_until_there_is_something_to_compact() {
        let t = Tokens::default();
        let frame = |ctx: &egui::Context,
                     state: &mut ContextTabState,
                     events: Vec<egui::Event>|
         -> (Option<ContextAction>, Option<egui::Rect>) {
            let mut action = None;
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(390.0, 900.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        action = show(ui, &t, state);
                    });
                },
            );
            let button = out.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(ts) if ts.galley.text() == "Compact session" => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()))
                }
                _ => None,
            });
            (action, button)
        };
        let click = |p: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(p),
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        for (blocked, want) in [
            (Some("Nothing to compact yet"), None),
            (Some("Available once the turn ends"), None),
            (None, Some(ContextAction::Compact)),
        ] {
            let ctx = egui::Context::default();
            let mut state = ContextTabState {
                view: Some(sample()),
                ..Default::default()
            };
            let _ = state.set_compact(blocked, None);
            let (_, button) = frame(&ctx, &mut state, vec![]);
            let at = button.expect("Compact session is always shown").center();
            let (_, _) = frame(&ctx, &mut state, vec![]);
            let (action, _) = frame(&ctx, &mut state, click(at));
            assert_eq!(action, want, "{blocked:?}");
        }
    }

    /// The tab at narrow, medium and wide dock widths: header, rows and footer fit and
    /// nothing paints outside the dock (#266).
    #[test]
    fn context_tab_fits_every_dock_width() {
        for width in [320.0_f32, 390.0, 620.0] {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let mut state = ContextTabState {
                view: Some(sample()),
                tools_open: true,
                ..Default::default()
            };
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(width, 900.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            show(ui, &t, &mut state);
                        });
                    },
                ));
            }
            let out = out.unwrap();
            let texts: Vec<(String, egui::Rect)> = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(ts) => Some((
                        ts.galley.text().to_string(),
                        ts.galley.rect.translate(ts.pos.to_vec2()),
                    )),
                    _ => None,
                })
                .collect();
            for want in [
                "65.1% used",
                "651.3K / 1M",
                "Messages",
                "500.0K",
                "50.0%",
                "Calibration",
                "workspace_read",
                "web_fetch",
                "48.7K until auto-summarize",
                "Compact session",
            ] {
                assert!(
                    texts.iter().any(|(s, _)| s == want),
                    "{width}: {want}: {texts:?}"
                );
            }
            assert!(
                !texts.iter().any(|(s, _)| s == "Facts"),
                "{width}: an empty row is left out"
            );
            for (s, r) in &texts {
                assert!(
                    r.right() <= width + 0.5,
                    "{width}: {s:?} clips at {}",
                    r.right()
                );
            }
        }
    }
}
