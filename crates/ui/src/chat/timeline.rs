// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Per-turn thinking disclosure and two-level tool-call timeline driven strictly from
//! host `ChatMessage.thinking` and `ChatMessage.tool_steps` (never `BusState.logs`).

use super::client::{ChatMessage, ChatToolStep};
use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, RichText, Sense, Stroke, Ui,
    Vec2,
};
use std::collections::HashSet;
use std::time::Duration;

const DETAIL_BG: Color32 = Color32::from_rgb(0x0E, 0x11, 0x17);
const ROW_BG: Color32 = Color32::from_rgb(0x12, 0x15, 0x1C);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineLink {
    MemoryAddr { raw: String, addr: u64 },
    ConsoleOp { op_id: String, tool: String },
}

/// One-line summary of the message's tool calls, or `None` when there are none.
pub fn summary_line(msg: &ChatMessage) -> Option<String> {
    let n = msg.tool_steps.len();
    if n == 0 {
        return None;
    }
    let total_ms: u64 = msg.tool_steps.iter().filter_map(|s| s.duration_ms).sum();
    let noun = if n == 1 { "tool call" } else { "tool calls" };
    Some(if total_ms > 0 {
        format!("{n} {noun} ({total_ms} ms)")
    } else {
        format!("{n} {noun}")
    })
}

/// Formats the thinking disclosure header label for either a live `WaitingModel` timer
/// or completed `ThinkingSegment`s.
pub fn thinking_label(msg: &ChatMessage, waiting_elapsed: Option<Duration>) -> Option<String> {
    if let Some(elapsed) = waiting_elapsed {
        let secs = elapsed.as_secs_f32();
        return Some(if secs >= 1.0 {
            format!("Thinking {:.1}s", secs)
        } else {
            "Thinking...".to_string()
        });
    }
    if msg.thinking.is_empty() {
        return None;
    }
    let total_ms: u64 = msg.thinking.iter().filter_map(|s| s.duration_ms).sum();
    if total_ms > 0 {
        Some(format!("Thought for {:.1}s", total_ms as f32 / 1000.0))
    } else if msg.thinking.len() == 1 {
        Some("Thinking".to_string())
    } else {
        Some(format!("Thinking ({} rounds)", msg.thinking.len()))
    }
}

/// Extracts the first `0x...` address (4..=16 hex digits) from a tool step's summary or args.
pub fn extract_step_addr(step: &ChatToolStep) -> Option<(String, u64)> {
    for src in [step.summary.as_deref(), step.args_preview.as_deref()]
        .into_iter()
        .flatten()
    {
        if let Some(found) = find_first_hex_addr(src) {
            return Some(found);
        }
    }
    None
}

fn find_first_hex_addr(s: &str) -> Option<(String, u64)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            let hex_len = bytes[i + 2..]
                .iter()
                .take_while(|b| b.is_ascii_hexdigit())
                .count();
            if (4..=16).contains(&hex_len) {
                let raw = &s[i..i + 2 + hex_len];
                if let Ok(addr) = u64::from_str_radix(&raw[2..], 16) {
                    return Some((raw.to_string(), addr));
                }
            }
        }
        i += 1;
    }
    None
}

#[allow(dead_code)]
pub fn show(ui: &mut Ui, t: &Tokens, msg: &ChatMessage) {
    if let Some(line) = summary_line(msg) {
        ui.label(RichText::new(line).color(t.muted).size(12.0));
    }
}

/// Renders collapsible thinking disclosure + two-level tool-call timeline for one assistant turn.
#[allow(clippy::too_many_arguments)]
pub fn show_rich(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    msg: &ChatMessage,
    waiting_elapsed: Option<Duration>,
    expanded_thinking: &mut HashSet<String>,
    expanded_groups: &mut HashSet<String>,
    expanded_steps: &mut HashSet<String>,
) -> Vec<TimelineLink> {
    let mut links = Vec::new();

    if let Some(label) = thinking_label(msg, waiting_elapsed) {
        let key = format!("think:{msg_key}");
        let open = expanded_thinking.contains(&key);
        let color = if waiting_elapsed.is_some() {
            let reduce = crate::motion::reduce_motion();
            let alpha = crate::motion::pulse_alpha(ui.input(|i| i.time), reduce);
            crate::motion::schedule_pulse(ui.ctx(), reduce);
            t.purple.gamma_multiply(alpha)
        } else {
            t.muted
        };
        let header_resp = icons::disclosure_button(
            ui,
            open,
            RichText::new(&label).size(11.5).color(color),
            color,
            t.ink,
        );
        if header_resp.clicked() && !msg.thinking.is_empty() {
            if open {
                expanded_thinking.remove(&key);
            } else {
                expanded_thinking.insert(key.clone());
            }
        }
        if open && !msg.thinking.is_empty() {
            Frame::NONE
                .fill(DETAIL_BG)
                .stroke(Stroke::new(1.0_f32, t.purple.gamma_multiply(0.30)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        for seg in &msg.thinking {
                            if msg.thinking.len() > 1 {
                                let meta = match seg.duration_ms {
                                    Some(ms) => format!("Round {} ({ms} ms)", seg.round),
                                    None => format!("Round {}", seg.round),
                                };
                                ui.label(
                                    RichText::new(meta)
                                        .color(t.purple)
                                        .font(FontId::monospace(10.5)),
                                );
                            }
                            ui.add(
                                Label::new(RichText::new(&seg.text).color(t.muted).size(12.0))
                                    .wrap(),
                            );
                        }
                    });
                });
        }
    }

    if let Some(summary) = summary_line(msg) {
        let group_key = format!("tools:{msg_key}");
        let any_active = msg
            .tool_steps
            .iter()
            .any(|s| matches!(s.status.as_deref(), Some("running" | "gated")));
        let has_error = msg
            .tool_steps
            .iter()
            .any(|s| s.status.as_deref() == Some("error"));
        // Auto-expand while active unless user explicitly toggled; otherwise honor expanded_groups.
        let open =
            expanded_groups.contains(&group_key) || (any_active && !msg.tool_steps.is_empty());
        let label_color = if has_error {
            t.danger
        } else if any_active {
            t.amber
        } else {
            t.muted
        };

        let header = icons::disclosure_button(
            ui,
            open,
            RichText::new(&summary).size(11.5).color(label_color),
            label_color,
            t.ink,
        );
        if header.clicked() {
            if expanded_groups.contains(&group_key) {
                expanded_groups.remove(&group_key);
            } else {
                expanded_groups.insert(group_key.clone());
            }
        }

        if open {
            Frame::NONE
                .fill(ROW_BG)
                .stroke(Stroke::new(1.0_f32, t.border.gamma_multiply(0.55)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for (idx, step) in msg.tool_steps.iter().enumerate() {
                            render_tool_step(ui, t, msg_key, idx, step, expanded_steps, &mut links);
                        }
                    });
                });
        }
    }

    links
}

fn render_tool_step(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    idx: usize,
    step: &ChatToolStep,
    expanded_steps: &mut HashSet<String>,
    links: &mut Vec<TimelineLink>,
) {
    let step_key = format!(
        "step:{msg_key}:{}",
        step.call_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| idx.to_string())
    );
    let has_detail = step
        .args_preview
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || step
            .output_preview
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    let open = expanded_steps.contains(&step_key);

    let status = step.status.as_deref().unwrap_or("ok");
    let dot_color = match status {
        "ok" => t.ok,
        "error" => t.danger,
        "running" | "gated" => t.amber,
        _ => t.muted,
    };
    let tool_name = if step.tool.is_empty() {
        "tool"
    } else {
        step.tool.as_str()
    };

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        ui.painter()
            .circle_filled(dot_rect.center(), 3.0, dot_color);

        if has_detail {
            let resp = icons::disclosure_button(
                ui,
                open,
                RichText::new(tool_name)
                    .font(FontId::monospace(11.5))
                    .color(t.ink),
                t.muted,
                t.ink,
            );
            if resp.clicked() {
                if open {
                    expanded_steps.remove(&step_key);
                } else {
                    expanded_steps.insert(step_key.clone());
                }
            }
        } else {
            ui.label(
                RichText::new(tool_name)
                    .font(FontId::monospace(11.5))
                    .color(t.ink),
            );
        }

        if let Some(summary) = step.summary.as_deref().filter(|s| !s.trim().is_empty()) {
            ui.add(
                Label::new(
                    RichText::new(summary)
                        .font(FontId::monospace(11.0))
                        .color(t.muted),
                )
                .truncate(),
            );
        }

        if let Some((raw, addr)) = extract_step_addr(step) {
            if link_chip(ui, &raw, t.cyan, "Inspect address in Memory") {
                links.push(TimelineLink::MemoryAddr { raw, addr });
            }
        }

        if let Some(op_id) = step.op_id.as_deref().filter(|s| !s.trim().is_empty()) {
            if link_chip(ui, op_id, t.purple, "Reveal op in Console") {
                links.push(TimelineLink::ConsoleOp {
                    op_id: op_id.to_string(),
                    tool: tool_name.to_string(),
                });
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(ms) = step.duration_ms {
                ui.label(
                    RichText::new(format!("{ms} ms"))
                        .font(FontId::monospace(10.5))
                        .color(t.muted),
                );
            }
            if status != "ok" {
                ui.label(
                    RichText::new(status)
                        .font(FontId::monospace(10.5))
                        .color(dot_color),
                );
            }
        });
    });

    if open && has_detail {
        Frame::NONE
            .fill(DETAIL_BG)
            .stroke(Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    if let Some(args) = step
                        .args_preview
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        ui.label(RichText::new("args").color(t.muted).size(10.0));
                        ui.add(
                            Label::new(
                                RichText::new(args)
                                    .font(FontId::monospace(11.0))
                                    .color(t.ink),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(out) = step
                        .output_preview
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        ui.label(RichText::new("output").color(t.muted).size(10.0));
                        ui.add(
                            Label::new(
                                RichText::new(out)
                                    .font(FontId::monospace(11.0))
                                    .color(t.muted),
                            )
                            .wrap(),
                        );
                    }
                });
            });
    }
}

fn link_chip(ui: &mut Ui, label: &str, accent: Color32, tip: &str) -> bool {
    Frame::NONE
        .fill(accent.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.35)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(label)
                        .font(FontId::monospace(10.5))
                        .color(accent),
                )
                .sense(Sense::click()),
            )
        })
        .inner
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::client::{ChatToolStep, ThinkingSegment};

    #[test]
    fn summary_counts_steps_and_sums_durations() {
        let mut msg = ChatMessage::local("assistant", "ok");
        assert_eq!(summary_line(&msg), None);
        msg.tool_steps = vec![
            ChatToolStep {
                tool: "get_regs".into(),
                duration_ms: Some(12),
                ..Default::default()
            },
            ChatToolStep {
                tool: "read_memory".into(),
                duration_ms: Some(30),
                ..Default::default()
            },
        ];
        assert_eq!(summary_line(&msg).as_deref(), Some("2 tool calls (42 ms)"));
        msg.tool_steps.truncate(1);
        msg.tool_steps[0].duration_ms = None;
        assert_eq!(summary_line(&msg).as_deref(), Some("1 tool call"));
    }

    #[test]
    fn thinking_label_formats_live_and_completed_durations() {
        let mut msg = ChatMessage::local("assistant", "done");
        assert_eq!(thinking_label(&msg, None), None);
        assert_eq!(
            thinking_label(&msg, Some(Duration::from_millis(2400))).as_deref(),
            Some("Thinking 2.4s")
        );
        msg.thinking = vec![ThinkingSegment {
            round: 1,
            text: "checked loop bounds".into(),
            duration_ms: Some(1500),
        }];
        assert_eq!(
            thinking_label(&msg, None).as_deref(),
            Some("Thought for 1.5s")
        );
    }

    #[test]
    fn extracts_memory_addr_from_tool_step() {
        let step = ChatToolStep {
            tool: "read_memory".into(),
            args_preview: Some(r#"{"addr":"0x401000","len":16}"#.into()),
            op_id: Some("op-0014".into()),
            ..Default::default()
        };
        assert_eq!(
            extract_step_addr(&step),
            Some(("0x401000".to_string(), 0x401000))
        );
    }

    #[test]
    fn headless_timeline_renders_thinking_and_expanded_steps() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut msg = ChatMessage::local("assistant", "done");
        msg.thinking = vec![ThinkingSegment {
            round: 1,
            text: "analyzing crash".into(),
            duration_ms: Some(900),
        }];
        msg.tool_steps = vec![ChatToolStep {
            call_id: Some("c1".into()),
            op_id: Some("op-0007".into()),
            tool: "read_memory".into(),
            args_preview: Some(r#"{"addr":"0x401000"}"#.into()),
            output_preview: Some(r#"{"bytes":"9090"}"#.into()),
            status: Some("ok".into()),
            duration_ms: Some(14),
            ..Default::default()
        }];
        let mut exp_t = HashSet::from(["think:m1".to_string()]);
        let mut exp_g = HashSet::from(["tools:m1".to_string()]);
        let mut exp_s = HashSet::from(["step:m1:c1".to_string()]);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(760.0, 500.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let links = show_rich(ui, &t, "m1", &msg, None, &mut exp_t, &mut exp_g, &mut exp_s);
                assert!(links.is_empty());
            });
        });
    }
}
