// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Guard / Constrain popover (`M`): turns the hex selection, the cursor word, or a region
//! into an advisory memory constraint (`POST /api/constraints` with `memory`).
//!
//! The popover is a constrained foreground `Area` (E10) over a transparent blocker, and the
//! hex canvas stops taking input while it is open (E11).

use super::live::GuardStatus;
use crate::chat::palette;
use crate::shell::{self, SegmentOption, TextInputOptions};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align2, CornerRadius, Frame, Id, Key, Order, Pos2, Rect, RichText, Sense, Stroke, Vec2,
};
use serde_json::{json, Value};

/// Mirrors the control's `MAX_MEMORY_CONSTRAINT_LEN`.
pub const MAX_GUARD_LEN: u64 = 64 * 1024 * 1024;
const POPOVER_W: f32 = 340.0;
const SCREEN_MARGIN: f32 = 8.0;
pub const POPOVER_ID: &str = "memory_guard_popover";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GuardRule {
    #[default]
    NoAgentWrite,
    ValueEq,
    ValueIn,
    Invariant,
}

impl GuardRule {
    pub const ALL: [GuardRule; 4] = [
        GuardRule::NoAgentWrite,
        GuardRule::ValueEq,
        GuardRule::ValueIn,
        GuardRule::Invariant,
    ];

    pub fn wire(self) -> &'static str {
        match self {
            Self::NoAgentWrite => "no_agent_write",
            Self::ValueEq => "value_eq",
            Self::ValueIn => "value_in",
            Self::Invariant => "invariant",
        }
    }

    pub fn needs_expr(self) -> bool {
        self != Self::NoAgentWrite
    }

    fn expr_hint(self) -> &'static str {
        match self {
            Self::NoAgentWrite => "",
            Self::ValueEq => "u32 == 0x1",
            Self::ValueIn => "u8 in [0, 1, 2]",
            Self::Invariant => "*(u64*)0x404008 != 0",
        }
    }
}

/// Popover state; `open` gates input to the hex canvas.
#[derive(Debug, Clone, Default)]
pub struct GuardPopover {
    pub open: bool,
    pub target_id: String,
    pub addr_input: String,
    pub len_input: String,
    pub rule: GuardRule,
    pub expr: String,
    pub text: String,
    pub intent: bool,
    pub region: Option<String>,
    pub error: Option<String>,
    /// Screen position the popover opens at (the cursor cell or the pointer).
    pub anchor: Option<Pos2>,
    /// Waiting for the POST reply.
    pub submitted: bool,
    /// Last painted rect, for layout checks.
    pub last_rect: Option<Rect>,
    /// Last painted "Add guard" button rect, for layout checks.
    pub last_add_rect: Option<Rect>,
    focus_text: bool,
}

impl GuardPopover {
    pub fn open_for(&mut self, target_id: &str, addr: u64, len: u64, region: Option<String>) {
        *self = Self {
            open: true,
            target_id: target_id.to_string(),
            addr_input: format!("0x{addr:x}"),
            len_input: len.max(1).to_string(),
            region,
            anchor: self.anchor,
            focus_text: true,
            ..Default::default()
        };
    }

    pub fn close(&mut self) {
        self.open = false;
        self.submitted = false;
        self.error = None;
    }

    /// The `/api/constraints` body, validated the way the control validates it.
    pub fn body(&self) -> Result<Value, String> {
        let tid = self.target_id.trim();
        let pid_ok = tid
            .strip_prefix("pid:")
            .and_then(|s| s.parse::<i32>().ok())
            .is_some_and(|p| p > 0);
        if !pid_ok {
            return Err("Guards need a live target (pid:N)".into());
        }
        let addr = parse_u64(&self.addr_input).ok_or("Address must be hex (0x...) or decimal")?;
        let len = parse_u64(&self.len_input).ok_or("Length must be a number")?;
        if len == 0 || len > MAX_GUARD_LEN {
            return Err(format!("Length must be 1..={MAX_GUARD_LEN} bytes"));
        }
        if addr.checked_add(len).is_none() {
            return Err("Address + length overflows".into());
        }
        let expr = self.expr.trim();
        if self.rule.needs_expr() && expr.is_empty() {
            return Err(format!("Rule {} needs an expression", self.rule.wire()));
        }
        let text = match self.text.trim() {
            "" => default_text(self.rule, addr, len, expr),
            t => t.to_string(),
        };
        let mut memory = json!({
            "target_id": tid,
            "addr": addr,
            "len": len,
            "rule": self.rule.wire(),
        });
        if self.rule.needs_expr() {
            memory["expr"] = json!(expr);
        }
        if let Some(r) = self.region.as_deref().filter(|r| !r.is_empty()) {
            memory["region"] = json!(r);
        }
        Ok(json!({
            "kind": if self.intent { "intent" } else { "contract" },
            "text": text,
            "memory": memory,
        }))
    }
}

fn default_text(rule: GuardRule, addr: u64, len: u64, expr: &str) -> String {
    match rule {
        GuardRule::NoAgentWrite => format!("Agent must not write 0x{addr:x} +{len} B"),
        _ => format!("Keep 0x{addr:x} +{len} B: {expr}"),
    }
}

fn parse_u64(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u64::from_str_radix(h, 16).ok(),
        None => s.parse().ok(),
    }
}

/// What the popover asked for this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum GuardOutcome {
    None,
    Submit(Value),
    Closed,
}

/// Paints the popover when open. `status` is the feed's last guard result.
pub fn draw_guard_popover(
    ctx: &egui::Context,
    t: &Tokens,
    pop: &mut GuardPopover,
    status: Option<&GuardStatus>,
) -> GuardOutcome {
    if !pop.open {
        return GuardOutcome::None;
    }
    if pop.submitted {
        match status {
            Some(GuardStatus::Added(_)) => {
                pop.close();
                return GuardOutcome::Closed;
            }
            Some(GuardStatus::Failed(e)) => {
                pop.submitted = false;
                pop.error = Some(e.clone());
            }
            _ => {}
        }
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
        pop.close();
        return GuardOutcome::Closed;
    }

    let screen = ctx.screen_rect();
    let mut outcome = GuardOutcome::None;

    // Transparent blocker under the popover: clicks outside close it and never reach the canvas.
    let blocker = egui::Area::new(Id::new("memory_guard_blocker"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| ui.allocate_rect(screen, Sense::click()));
    if blocker.inner.clicked() {
        pop.close();
        return GuardOutcome::Closed;
    }

    let w = POPOVER_W
        .min(screen.width() - 2.0 * SCREEN_MARGIN)
        .max(160.0);
    let anchor = pop
        .anchor
        .unwrap_or(screen.center() - Vec2::new(w * 0.5, 120.0));
    let pos = Pos2::new(
        anchor.x.clamp(
            screen.left() + SCREEN_MARGIN,
            (screen.right() - w - SCREEN_MARGIN).max(0.0),
        ),
        anchor.y.max(screen.top() + SCREEN_MARGIN),
    );
    let pop_id = Id::new(POPOVER_ID);
    let offset = shell::keyed_popup_offset(
        ctx,
        pop_id,
        (
            &pop.target_id,
            pop.anchor.map(|a| (a.x.to_bits(), a.y.to_bits())),
        ),
    );
    let area = egui::Area::new(pop_id)
        .order(Order::Foreground)
        .constrain(true)
        .fixed_pos(pos + offset)
        .pivot(Align2::LEFT_TOP)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(t.bg_chrome)
                .stroke(Stroke::new(1.0_f32, shell::CONTROL_BORDER))
                .corner_radius(CornerRadius::same(shell::CONTROL_RADIUS + 3))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    let inner = w - 20.0;
                    ui.set_width(inner);
                    ui.set_max_width(inner);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    // The title and target lines drag the popover; the fields sit on top.
                    let band = Rect::from_min_size(
                        ui.max_rect().min - Vec2::splat(10.0),
                        Vec2::new(w, 10.0 + 36.0),
                    );
                    shell::popup_drag_handle(ui, pop_id, band);
                    ui.style_mut().interaction.selectable_labels = false;
                    draw_form(ui, t, pop, inner, status, &mut outcome);
                });
        });
    pop.last_rect = Some(area.response.rect);
    outcome
}

fn draw_form(
    ui: &mut egui::Ui,
    t: &Tokens,
    pop: &mut GuardPopover,
    inner: f32,
    status: Option<&GuardStatus>,
    outcome: &mut GuardOutcome,
) {
    let title = format!(
        "GUARD {} +{} B",
        pop.addr_input.trim(),
        pop.len_input.trim()
    );
    ui.add(
        egui::Label::new(
            RichText::new(title)
                .monospace()
                .size(12.0)
                .color(palette::VIOLET_TEXT),
        )
        .truncate(),
    );
    let sub = match pop.region.as_deref() {
        Some(r) => format!("{} - {r}", pop.target_id),
        None => pop.target_id.clone(),
    };
    ui.add(egui::Label::new(RichText::new(sub).size(10.5).color(t.muted)).truncate());

    let field_w = ((inner - 6.0) / 2.0).max(60.0);
    ui.horizontal_wrapped(|ui| {
        shell::themed_text_input(
            ui,
            t,
            "memory_guard_addr",
            &mut pop.addr_input,
            TextInputOptions::new("0x...", field_w).monospace(true),
        );
        shell::themed_text_input(
            ui,
            t,
            "memory_guard_len",
            &mut pop.len_input,
            TextInputOptions::new("Length (B)", field_w).monospace(true),
        );
    });

    let options: Vec<SegmentOption<'_, GuardRule>> = GuardRule::ALL
        .iter()
        .map(|r| SegmentOption::new(*r, r.wire()))
        .collect();
    shell::themed_segmented_control(ui, t, "memory_guard_rule", &mut pop.rule, &options);
    if pop.rule.needs_expr() {
        shell::themed_text_input(
            ui,
            t,
            "memory_guard_expr",
            &mut pop.expr,
            TextInputOptions::new(pop.rule.expr_hint(), inner).monospace(true),
        );
    }
    let text = shell::themed_text_input(
        ui,
        t,
        "memory_guard_text",
        &mut pop.text,
        TextInputOptions::new("Why (optional)", inner),
    )
    .text_response;
    if std::mem::take(&mut pop.focus_text) {
        text.request_focus();
    }
    shell::themed_checkbox(ui, t, &mut pop.intent, "Intent (soft) instead of contract");
    ui.add(
        egui::Label::new(
            RichText::new("Advisory: flags agent writes at the Mutation Gate; no HW watch")
                .size(10.0)
                .color(t.muted),
        )
        .truncate(),
    );

    if let Some(e) = pop.error.as_deref() {
        ui.add(egui::Label::new(RichText::new(e).size(10.5).color(t.danger)).wrap());
    } else if pop.submitted && status == Some(&GuardStatus::Sending) {
        ui.label(RichText::new("Sending...").size(10.5).color(t.muted));
    }

    ui.horizontal(|ui| {
        let enter = text.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let add = shell::themed_primary_button(ui, t, "Add guard", !pop.submitted);
        pop.last_add_rect = Some(add.rect);
        if add.clicked() || (enter && !pop.submitted) {
            match pop.body() {
                Ok(body) => {
                    pop.error = None;
                    pop.submitted = true;
                    *outcome = GuardOutcome::Submit(body);
                }
                Err(e) => pop.error = Some(e),
            }
        }
        if shell::themed_secondary_button(ui, t, "Cancel", true).clicked() {
            pop.close();
            *outcome = GuardOutcome::Closed;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::api::tests::fixture;

    fn run(ctx: &egui::Context, w: f32, h: f32, f: impl FnMut(&egui::Context)) {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                ..Default::default()
            },
            f,
        );
    }

    #[test]
    fn body_matches_the_control_memory_schema() {
        let mut p = GuardPopover::default();
        p.open_for(
            "pid:40",
            0x404000,
            16,
            Some("/usr/local/bin/memfixture".into()),
        );
        p.text = "Do not overwrite the fixture header globals".into();
        let body = p.body().unwrap();
        let want: Value = serde_json::from_str(&fixture("constraint_memory.json")).unwrap();
        assert_eq!(body["kind"], want["kind"]);
        assert_eq!(body["text"], want["text"]);
        assert_eq!(body["memory"], want["memory"]);

        p.rule = GuardRule::ValueEq;
        assert!(p.body().unwrap_err().contains("needs an expression"));
        p.expr = "u32 == 1".into();
        p.intent = true;
        p.text.clear();
        let b = p.body().unwrap();
        assert_eq!(b["kind"], "intent");
        assert_eq!(b["memory"]["rule"], "value_eq");
        assert_eq!(b["memory"]["expr"], "u32 == 1");
        assert_eq!(b["text"], "Keep 0x404000 +16 B: u32 == 1");
    }

    #[test]
    fn body_rejects_what_the_control_rejects() {
        let mut p = GuardPopover::default();
        p.open_for("pid:40", 0x10, 4, None);
        p.len_input = "0".into();
        assert!(p.body().is_err());
        p.len_input = (MAX_GUARD_LEN + 1).to_string();
        assert!(p.body().is_err());
        p.len_input = "16".into();
        p.addr_input = "0xffffffffffffffff".into();
        assert!(p.body().unwrap_err().contains("overflows"));
        p.addr_input = "zz".into();
        assert!(p.body().is_err());
        p.addr_input = "4096".into();
        assert_eq!(p.body().unwrap()["memory"]["addr"], 4096);
        p.target_id = "pid:0".into();
        assert!(p.body().is_err());
        p.target_id = String::new();
        assert!(p.body().is_err());
    }

    #[test]
    fn popover_is_constrained_on_screen_at_760x700_and_150_percent_dpi_widths() {
        for (w, h) in [
            (760.0, 700.0),
            (506.0, 700.0),
            (375.0, 640.0),
            (336.0, 600.0),
        ] {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let mut p = GuardPopover::default();
            p.open_for(
                "pid:40",
                0x404000,
                16,
                Some("/a/very/long/path/to/the/target".into()),
            );
            p.anchor = Some(Pos2::new(w - 20.0, h - 30.0));
            for _ in 0..3 {
                run(&ctx, w, h, |ctx| {
                    egui::CentralPanel::default().show(ctx, |_| {});
                    let _ = draw_guard_popover(ctx, &t, &mut p, None);
                });
            }
            let r = p.last_rect.expect("painted");
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            assert!(
                screen.expand(0.5).contains_rect(r),
                "popover {r:?} escapes {w}x{h}"
            );
            assert!(r.width() <= POPOVER_W + 2.5, "too wide at {w}: {r:?}");
            assert!(r.width() >= 150.0, "usable at {w}: {r:?}");
        }
    }

    #[test]
    fn add_guard_is_a_control_height_kit_button() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut p = GuardPopover::default();
        p.open_for("pid:40", 0x404000, 16, None);
        for _ in 0..2 {
            run(&ctx, 760.0, 700.0, |ctx| {
                let _ = draw_guard_popover(ctx, &t, &mut p, None);
            });
        }
        let add = p.last_add_rect.expect("Add guard painted");
        assert!(
            (add.height() - shell::CONTROL_HEIGHT).abs() < 0.5,
            "Add guard lands on CONTROL_HEIGHT: {add:?}"
        );
        let pop = p.last_rect.expect("popover painted");
        assert!(pop.contains_rect(add), "{add:?} inside {pop:?}");
    }

    #[test]
    fn esc_and_outside_click_close_and_never_reach_the_canvas() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut p = GuardPopover::default();
        p.open_for("pid:40", 0x404000, 4, None);
        let canvas_clicked = std::cell::Cell::new(false);
        let frame = |ctx: &egui::Context, p: &mut GuardPopover, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let r = ui.interact(
                            Rect::from_min_size(Pos2::new(0.0, 600.0), Vec2::new(100.0, 90.0)),
                            Id::new("fake_canvas"),
                            Sense::click(),
                        );
                        canvas_clicked.set(canvas_clicked.get() || r.clicked());
                    });
                    let _ = draw_guard_popover(ctx, &t, p, None);
                },
            );
        };
        frame(&ctx, &mut p, vec![]);
        frame(&ctx, &mut p, vec![]);
        let at = Pos2::new(50.0, 650.0);
        frame(
            &ctx,
            &mut p,
            vec![
                egui::Event::PointerMoved(at),
                egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(!p.open, "outside click closes the popover");
        assert!(
            !canvas_clicked.get(),
            "the click never reaches the canvas (E11)"
        );

        p.open_for("pid:40", 0x404000, 4, None);
        frame(
            &ctx,
            &mut p,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!p.open, "Esc closes the popover");
    }

    #[test]
    fn submit_waits_for_the_reply_then_closes_or_shows_the_error() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut p = GuardPopover::default();
        p.open_for("pid:40", 0x404000, 4, None);
        p.submitted = true;
        run(&ctx, 760.0, 700.0, |ctx| {
            let _ = draw_guard_popover(ctx, &t, &mut p, Some(&GuardStatus::Failed("bad".into())));
        });
        assert!(p.open && !p.submitted);
        assert_eq!(p.error.as_deref(), Some("bad"));
        p.submitted = true;
        let mut out = GuardOutcome::None;
        run(&ctx, 760.0, 700.0, |ctx| {
            out = draw_guard_popover(ctx, &t, &mut p, Some(&GuardStatus::Added("c:1".into())));
        });
        assert_eq!(out, GuardOutcome::Closed);
        assert!(!p.open);
    }
}
