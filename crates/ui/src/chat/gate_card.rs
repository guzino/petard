// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Inline Mutation Gate band drawn between the stream and the composer while the run is
//! paused before an intrusive call.
//!
//! Body comes from `pause.memory_preview` (before / proposed bytes, changed bytes on amber,
//! guard hits) and falls back to `pause.args_detail`. Actions (D8, explicit LTR):
//! `Approve (F10)`, `Reject`, `Inspect in Memory`. Approve goes through the same
//! once-per-pause latch as F10 in `transport`, so the two can never both dispatch.

use crate::memory::api::decode_hex;
use crate::theme::Tokens;
use crate::transport::{self, PauseBoundary, PauseReason, RunSnapshot, RunState};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, Ui, UiBuilder,
    Vec2,
};

const PAD: f32 = 10.0;
const INSET_L: f32 = 14.0;
const HEADER_H: f32 = 22.0;
const LINE_H: f32 = 18.0;
const NOTE_H: f32 = 16.0;
const ACTIONS_H: f32 = 30.0;
const GAP_BELOW: f32 = 6.0;
const MAX_DETAIL_LINES: usize = 4;
const MAX_BYTES: usize = 16;
const MONO_SIZE: f32 = 12.0;
/// Layout width of one monospace cell at `MONO_SIZE`; kept fixed so heights and byte counts
/// are known before fonts are available.
const MONO_CELL_W: f32 = 7.5;
const DIFF_LABEL_W: f32 = 76.0;
const COMPACT_MAX: f32 = 620.0;

/// What the user chose on the gate band.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GateAction {
    Approve,
    /// Stop the turn at this gate (the band's "Stop turn").
    Reject,
    /// Refuse this call and let the turn go on; the agent gets the note (#982).
    Deny(String),
    Inspect,
}

/// The Deny button's kind on the band, before a note is attached.
const DENY_KIND: &str = "deny";
/// Longest note the band sends with a Deny (the host keeps 2000 characters).
pub const DENY_NOTE_MAX: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteDiff {
    pub before: Option<Vec<u8>>,
    pub proposed: Vec<u8>,
}

impl ByteDiff {
    pub fn changed(&self, i: usize) -> bool {
        match &self.before {
            Some(b) => b.get(i) != self.proposed.get(i),
            None => false,
        }
    }
}

/// Everything the band shows, derived from one run snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateView {
    pub pause_id: Option<u64>,
    pub tool: String,
    pub class: Option<String>,
    pub target_line: Option<String>,
    pub diff: Option<ByteDiff>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
    pub detail_lines: Vec<String>,
    pub approve_sent: bool,
    pub inspectable: bool,
}

impl GateView {
    fn body_height(&self) -> f32 {
        let diff_rows = match &self.diff {
            Some(d) if d.before.is_some() => 2.0,
            Some(_) => 1.0,
            None => 0.0,
        };
        let target = if self.target_line.is_some() {
            LINE_H
        } else {
            0.0
        };
        target
            + diff_rows * LINE_H
            + self.notes.len() as f32 * NOTE_H
            + self.warnings.len() as f32 * NOTE_H
            + self.detail_lines.len() as f32 * NOTE_H
    }

    pub fn height(&self) -> f32 {
        PAD * 2.0 + HEADER_H + self.body_height() + ACTIONS_H + GAP_BELOW
    }
}

/// A gate pause: paused before (never after) a call, for the Mutation Gate.
pub fn is_gate_pause(run: &RunSnapshot) -> bool {
    run.state == RunState::Paused
        && run.pause.as_ref().is_some_and(|p| {
            p.reason == PauseReason::MutationGate && p.boundary != PauseBoundary::Post
        })
}

/// Bytes that fit on one diff row of a `col_w` column.
pub fn bytes_per_row(col_w: f32) -> usize {
    let avail = col_w - INSET_L - PAD - DIFF_LABEL_W;
    ((avail / (3.0 * MONO_CELL_W)).floor().max(1.0) as usize).min(MAX_BYTES)
}

pub fn gate_view(run: &RunSnapshot, approved_pause: Option<u64>, col_w: f32) -> Option<GateView> {
    if !is_gate_pause(run) {
        return None;
    }
    let p = run.pause.as_ref()?;
    let tool = p.tool.clone().unwrap_or_else(|| "tool call".into());
    let mut notes = Vec::new();
    let mut warnings = Vec::new();
    let mut detail_lines = Vec::new();
    let mut target_line = None;
    let mut diff = None;
    let preview = p.memory_preview.as_ref();
    if let Some(m) = preview {
        let addr = if m.addr_hex.is_empty() {
            format!("0x{:x}", m.addr)
        } else {
            m.addr_hex.clone()
        };
        let mut parts = Vec::new();
        if !m.target.is_empty() {
            parts.push(m.target.clone());
        }
        match (m.region.as_deref(), m.perms.as_deref()) {
            (Some(r), Some(perms)) => parts.push(format!("{r} ({perms})")),
            (Some(r), None) => parts.push(r.to_string()),
            (None, Some(perms)) => parts.push(format!("({perms})")),
            (None, None) => {}
        }
        parts.push(format!("{addr} +{} B", m.len));
        target_line = Some(parts.join("  |  "));
        let fit = bytes_per_row(col_w);
        let proposed = decode_hex(&m.proposed_hex).unwrap_or_default();
        let before = m.before_hex.as_deref().and_then(|h| decode_hex(h).ok());
        let shown = proposed.len().min(fit);
        if let Some(e) = m.before_error.as_deref().filter(|_| before.is_none()) {
            notes.push(format!("Before unavailable: {e}"));
        }
        if shown < m.len.max(proposed.len()) || m.is_truncated() {
            notes.push(format!(
                "Showing first {shown} B of {} B",
                m.len.max(proposed.len())
            ));
        }
        if m.perms
            .as_deref()
            .is_some_and(|s| s.contains('w') && s.contains('x'))
        {
            warnings.push("Region is writable and executable".into());
        }
        warnings.extend(
            m.guard_hits
                .iter()
                .map(|h| format!("Overlaps Memory Guard: {h} (advisory)")),
        );
        diff = Some(ByteDiff {
            before: before.map(|b| b.into_iter().take(shown).collect()),
            proposed: proposed.into_iter().take(shown).collect(),
        });
    } else {
        if !p.summary.trim().is_empty() {
            target_line = Some(p.summary.trim().to_string());
        }
        if let Some(d) = p.args_detail.as_deref() {
            let lines: Vec<&str> = d.lines().filter(|l| !l.trim().is_empty()).collect();
            detail_lines.extend(lines.iter().take(MAX_DETAIL_LINES).map(|l| l.to_string()));
            if lines.len() > MAX_DETAIL_LINES {
                notes.push(format!("+{} more lines", lines.len() - MAX_DETAIL_LINES));
            }
        }
    }
    Some(GateView {
        pause_id: run.pause_id,
        inspectable: preview.is_some() || tool == "write_memory",
        tool,
        class: p.class.clone(),
        target_line,
        diff,
        notes,
        warnings,
        detail_lines,
        approve_sent: run.pause_id.is_some() && approved_pause == run.pause_id,
    })
}

/// Height the band will take this frame, so the page can reserve it before the stream.
pub fn reserved_height(run: Option<&RunSnapshot>, col_w: f32) -> f32 {
    run.and_then(|r| gate_view(r, None, col_w))
        .map(|v| v.height())
        .unwrap_or(0.0)
}

pub fn show(ui: &mut Ui, t: &Tokens, run: Option<&RunSnapshot>) -> Option<GateAction> {
    let col_w = ui.available_width();
    let view = run.and_then(|r| gate_view(r, transport::gate_approval_sent_pause(), col_w))?;
    draw(ui, t, &view).0
}

/// Draws the band; also returns the action button rects (LTR) for layout checks.
fn draw(ui: &mut Ui, t: &Tokens, v: &GateView) -> (Option<GateAction>, Vec<Rect>) {
    let w = ui.available_width();
    let compact = w < COMPACT_MAX;
    ui.spacing_mut().item_spacing.y = 0.0;
    let (outer, _) = ui.allocate_exact_size(Vec2::new(w, v.height()), Sense::hover());
    let rect = Rect::from_min_size(outer.min, Vec2::new(w, v.height() - GAP_BELOW));
    let amber = super::palette::AMBER_TEXT;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, super::palette::R_CARD, super::palette::SURFACE_1);
    let bar = Rect::from_min_size(
        rect.min + Vec2::new(2.0, 6.0),
        Vec2::new(3.0, rect.height() - 12.0),
    );
    painter.rect_filled(bar, CornerRadius::same(2), amber);

    let x0 = rect.left() + INSET_L;
    let right = rect.right() - PAD;
    let mut y = rect.top() + PAD;
    let small = FontId::proportional(11.5);

    let mid = y + HEADER_H / 2.0;
    paint_shield(&painter, Pos2::new(x0 + 6.0, mid), amber);
    let title = match (compact, v.pause_id) {
        (true, _) => format!("GATE . {}", v.tool),
        (false, Some(id)) => format!("MUTATION GATE . pause #{id}"),
        (false, None) => "MUTATION GATE".into(),
    };
    let title_r = painter.text(
        Pos2::new(x0 + 18.0, mid),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(12.0),
        amber,
    );
    if !compact {
        let pill = match &v.class {
            Some(c) => format!("{} . {c}", v.tool),
            None => v.tool.clone(),
        };
        let clip = Rect::from_min_max(
            Pos2::new(title_r.right() + 12.0, y),
            Pos2::new(right, y + HEADER_H),
        );
        painter.with_clip_rect(clip).text(
            Pos2::new(right, mid),
            Align2::RIGHT_CENTER,
            pill,
            small.clone(),
            super::palette::TEXT_MUTED,
        );
    }
    y += HEADER_H;

    let line = |y: f32, h: f32, text: &str, font: &FontId, color: Color32| {
        painter.text(
            Pos2::new(x0, y + h / 2.0),
            Align2::LEFT_CENTER,
            text,
            font.clone(),
            color,
        );
    };
    if let Some(tl) = &v.target_line {
        line(y, LINE_H, tl, &small, super::palette::TEXT_HEADING);
        y += LINE_H;
    }
    if let Some(d) = &v.diff {
        if let Some(before) = &d.before {
            paint_bytes(&painter, t, x0, y, "Before:", before, d, false);
            y += LINE_H;
        }
        paint_bytes(&painter, t, x0, y, "Proposed:", &d.proposed, d, true);
        y += LINE_H;
    }
    for l in &v.detail_lines {
        line(
            y,
            NOTE_H,
            l,
            &FontId::monospace(11.0),
            super::palette::TEXT_MUTED,
        );
        y += NOTE_H;
    }
    for n in &v.notes {
        line(
            y,
            NOTE_H,
            n,
            &FontId::proportional(11.0),
            super::palette::TEXT_MUTED,
        );
        y += NOTE_H;
    }
    for wmsg in &v.warnings {
        line(
            y,
            NOTE_H,
            &format!("[!] {wmsg}"),
            &FontId::proportional(11.0),
            amber,
        );
        y += NOTE_H;
    }

    let mut action = None;
    let mut rects = Vec::new();
    let mut x = x0;
    let approve_label = if v.approve_sent {
        "Approve sent"
    } else {
        "Approve (F10)"
    };
    let mut buttons: Vec<(GateAction, &str, &str, bool)> = vec![
        (
            GateAction::Approve,
            approve_label,
            "Let this call run once (F10, also while typing)",
            !v.approve_sent,
        ),
        (
            GateAction::Deny(DENY_KIND.into()),
            "Deny",
            "Do not run this call; the agent goes on and gets your note",
            !v.approve_sent,
        ),
        (
            GateAction::Reject,
            "Stop turn",
            "Stop the turn at this gate (Shift+F5)",
            true,
        ),
    ];
    if v.inspectable {
        let label = if compact {
            "Memory"
        } else {
            "Inspect in Memory"
        };
        buttons.push((
            GateAction::Inspect,
            label,
            "Show the pending write in Memory",
            true,
        ));
    }
    let btn_y = y + (ACTIONS_H - 24.0) / 2.0;
    for (act, label, tip, enabled) in buttons {
        let text_w = ui.fonts(|f| {
            f.layout_no_wrap(label.to_string(), small.clone(), Color32::WHITE)
                .size()
                .x
        });
        let bw = (text_w + 20.0).min((right - x).max(0.0));
        let r = Rect::from_min_size(Pos2::new(x, btn_y), Vec2::new(bw, 24.0));
        let (fill, color) = match act {
            GateAction::Approve => (super::palette::AMBER_TINT, super::palette::AMBER_TEXT),
            GateAction::Reject => (super::palette::ROSE_TINT, super::palette::ROSE_TEXT),
            GateAction::Deny(_) | GateAction::Inspect => {
                (super::palette::SURFACE_2, super::palette::TEXT_PRIMARY)
            }
        };
        let button = egui::Button::new(egui::RichText::new(label).font(small.clone()).color(color))
            .fill(fill)
            .stroke(Stroke::NONE)
            .corner_radius(super::palette::R_CTRL);
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt(("agents_gate_btn", &act))
                .max_rect(r),
        );
        let resp = child.add_enabled(enabled, button).on_hover_text(tip);
        if let GateAction::Deny(_) = act {
            if let Some(note) = deny_popup(ui, t, &resp, v.pause_id) {
                action = Some(GateAction::Deny(note));
            }
        } else if resp.clicked() {
            action = Some(act);
        }
        rects.push(r);
        x = r.right() + 8.0;
    }
    (action, rects)
}

/// The Deny button's popup: an optional note to the agent and "Deny call". Returns the
/// note (trimmed, maybe empty) when the person confirms.
fn deny_popup(
    ui: &mut Ui,
    t: &Tokens,
    button: &egui::Response,
    pause_id: Option<u64>,
) -> Option<String> {
    let popup_id = ui.id().with(("agents_gate_deny", pause_id));
    if button.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
    }
    let note_id = popup_id.with("note");
    let mut out = None;
    egui::popup_below_widget(
        ui,
        popup_id,
        button,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            ui.set_min_width(280.0);
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(
                egui::RichText::new("Deny this call. The agent goes on and reads your note.")
                    .size(11.5)
                    .color(super::palette::TEXT_SECONDARY),
            );
            let mut note: String = ui.data(|d| d.get_temp(note_id)).unwrap_or_default();
            let field = crate::widgets::themed_text_input(
                ui,
                t,
                ("agents_gate_deny_note", pause_id),
                &mut note,
                crate::widgets::TextInputOptions::new("Note to the agent (optional)", 280.0),
            );
            if button.clicked() {
                field.text_response.request_focus();
            }
            if note.chars().count() > DENY_NOTE_MAX {
                note = note.chars().take(DENY_NOTE_MAX).collect();
            }
            let enter =
                field.text_response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let send = crate::widgets::themed_danger_button(ui, t, "Deny call", true)
                .on_hover_text("Skip this call and send the note")
                .clicked();
            if send || enter {
                out = Some(note.trim().to_string());
                ui.data_mut(|d| d.remove::<String>(note_id));
                ui.memory_mut(|m| m.close_popup());
            } else {
                ui.data_mut(|d| d.insert_temp(note_id, note));
            }
        },
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn paint_bytes(
    p: &egui::Painter,
    t: &Tokens,
    x0: f32,
    y: f32,
    label: &str,
    bytes: &[u8],
    diff: &ByteDiff,
    proposed: bool,
) {
    let mid = y + LINE_H / 2.0;
    let font = FontId::monospace(MONO_SIZE);
    p.text(
        Pos2::new(x0, mid),
        Align2::LEFT_CENTER,
        label,
        font.clone(),
        t.muted,
    );
    let mut x = x0 + DIFF_LABEL_W;
    for (i, b) in bytes.iter().enumerate() {
        let changed = diff.changed(i);
        let cell = Rect::from_min_size(
            Pos2::new(x - 2.0, mid - 8.0),
            Vec2::new(2.0 * MONO_CELL_W + 4.0, 16.0),
        );
        if proposed && changed {
            p.rect_filled(cell, CornerRadius::same(3), t.amber.gamma_multiply(0.22));
        }
        let color = if proposed { t.ink } else { t.muted };
        p.text(
            Pos2::new(x, mid),
            Align2::LEFT_CENTER,
            format!("{b:02x}"),
            font.clone(),
            color,
        );
        x += 3.0 * MONO_CELL_W;
    }
}

/// Small hollow shield with a `!` inside, the gate mark.
fn paint_shield(p: &egui::Painter, c: Pos2, color: Color32) {
    let pts = vec![
        Pos2::new(c.x - 5.0, c.y - 6.0),
        Pos2::new(c.x + 5.0, c.y - 6.0),
        Pos2::new(c.x + 5.0, c.y + 0.5),
        Pos2::new(c.x, c.y + 6.5),
        Pos2::new(c.x - 5.0, c.y + 0.5),
    ];
    p.add(Shape::closed_line(pts, Stroke::new(1.5_f32, color)));
    p.line_segment(
        [Pos2::new(c.x, c.y - 3.5), Pos2::new(c.x, c.y + 0.5)],
        Stroke::new(1.5_f32, color),
    );
    p.circle_filled(Pos2::new(c.x, c.y + 2.8), 0.9, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{MemoryPreview, PauseInfo};

    fn gate_run(preview: Option<MemoryPreview>, detail: Option<&str>) -> RunSnapshot {
        RunSnapshot {
            epoch: "gate-card".into(),
            turn_id: Some("t-1".into()),
            state: RunState::Paused,
            pause_id: Some(12),
            pause: Some(PauseInfo {
                reason: PauseReason::MutationGate,
                boundary: PauseBoundary::Pre,
                tool: Some("write_memory".into()),
                class: Some("mutate-live".into()),
                intrusive: true,
                summary: "write_memory 4 B at 0x401000".into(),
                args_detail: detail.map(str::to_string),
                memory_preview: preview,
            }),
            ..Default::default()
        }
    }

    fn preview() -> MemoryPreview {
        MemoryPreview {
            target: "pid 40 hello".into(),
            addr: 0x401000,
            addr_hex: "0x401000".into(),
            len: 4,
            proposed_hex: "2a000000".into(),
            before_hex: Some("01000000".into()),
            region: Some("hello".into()),
            perms: Some("rw-p".into()),
            guard_hits: vec!["no_agent_write 0x401000+4".into()],
            ..Default::default()
        }
    }

    #[test]
    fn only_a_pre_call_mutation_gate_pause_shows_the_band() {
        let gate = gate_run(Some(preview()), None);
        assert!(gate_view(&gate, None, 760.0).is_some());
        let mut running = gate.clone();
        running.state = RunState::Running;
        assert!(gate_view(&running, None, 760.0).is_none());
        let mut step = gate.clone();
        if let Some(p) = step.pause.as_mut() {
            p.reason = PauseReason::Step;
        }
        assert!(gate_view(&step, None, 760.0).is_none());
        let mut post = gate.clone();
        if let Some(p) = post.pause.as_mut() {
            p.boundary = PauseBoundary::Post;
        }
        assert!(gate_view(&post, None, 760.0).is_none());
        assert_eq!(reserved_height(Some(&running), 760.0), 0.0);
        assert_eq!(reserved_height(None, 760.0), 0.0);
    }

    #[test]
    fn memory_preview_drives_target_diff_and_guard_warning() {
        let v = gate_view(&gate_run(Some(preview()), None), None, 760.0).expect("gate");
        assert_eq!(
            v.target_line.as_deref(),
            Some("pid 40 hello  |  hello (rw-p)  |  0x401000 +4 B")
        );
        let d = v.diff.as_ref().expect("diff");
        assert_eq!(d.proposed, vec![0x2a, 0, 0, 0]);
        assert!(d.changed(0) && !d.changed(1));
        assert_eq!(
            v.warnings,
            ["Overlaps Memory Guard: no_agent_write 0x401000+4 (advisory)"]
        );
        assert!(v.notes.is_empty() && v.inspectable && !v.approve_sent);
    }

    #[test]
    fn fault_safe_before_error_truncation_and_wx_region() {
        let mut m = preview();
        m.before_hex = None;
        m.before_error = Some("target running".into());
        m.perms = Some("rwxp".into());
        m.len = 64;
        m.proposed_hex = "00".repeat(64);
        m.truncated = Some(true);
        m.guard_hits.clear();
        let v = gate_view(&gate_run(Some(m), None), None, 375.0).expect("gate");
        let d = v.diff.as_ref().expect("diff");
        assert!(d.before.is_none());
        assert_eq!(d.proposed.len(), bytes_per_row(375.0));
        assert_eq!(v.notes[0], "Before unavailable: target running");
        assert!(v.notes[1].starts_with("Showing first "));
        assert_eq!(v.warnings, ["Region is writable and executable"]);
    }

    #[test]
    fn falls_back_to_args_detail_without_a_preview() {
        let detail = "path: src/main.c\nline 1\nline 2\nline 3\nline 4\nline 5";
        let mut run = gate_run(None, Some(detail));
        if let Some(p) = run.pause.as_mut() {
            p.tool = Some("workspace_write".into());
        }
        let v = gate_view(&run, None, 760.0).expect("gate");
        assert!(v.diff.is_none());
        assert_eq!(v.detail_lines.len(), MAX_DETAIL_LINES);
        assert_eq!(v.notes, ["+2 more lines"]);
        assert_eq!(
            v.target_line.as_deref(),
            Some("write_memory 4 B at 0x401000")
        );
        assert!(!v.inspectable, "no Memory jump for a workspace write");
    }

    #[test]
    fn approve_is_disabled_once_sent_for_this_pause() {
        let run = gate_run(Some(preview()), None);
        assert!(gate_view(&run, Some(12), 760.0).expect("gate").approve_sent);
        assert!(!gate_view(&run, Some(11), 760.0).expect("gate").approve_sent);
    }

    fn frame(
        ctx: &egui::Context,
        w: f32,
        v: &GateView,
        events: Vec<egui::Event>,
    ) -> (Option<GateAction>, Vec<Rect>, f32, String) {
        let t = Tokens::default();
        let mut res = (None, Vec::new(), 0.0);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 500.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        let top = ui.cursor().top();
                        let (a, r) = draw(ui, &t, v);
                        res = (a, r, ui.cursor().top() - top);
                    });
            },
        );
        (res.0, res.1, res.2, format!("{:?}", out.shapes))
    }

    #[test]
    fn band_layout_is_ltr_in_column_and_matches_reserved_height() {
        for w in [760.0, 686.0, 422.0, 375.0, 336.0] {
            let run = gate_run(Some(preview()), None);
            let v = gate_view(&run, None, w).expect("gate");
            let ctx = egui::Context::default();
            let (_, rects, used_h, painted) = frame(&ctx, w, &v, vec![]);
            assert_eq!(rects.len(), 4);
            assert!(
                rects.windows(2).all(|p| p[0].right() < p[1].left()),
                "LTR at {w}"
            );
            assert!(
                rects.iter().all(|r| r.right() <= w + 0.5),
                "in column at {w}"
            );
            assert!(
                (used_h - reserved_height(Some(&run), w)).abs() < 1.0,
                "height at {w}"
            );
            assert!(painted.contains("Approve (F10)"));
            assert!(painted.contains("Stop turn"));
            assert!(painted.contains("Deny"));
            assert!(
                !painted.contains("Approve & Run"),
                "D8: no Approve & Run in Core v1"
            );
        }
    }

    /// Move+press in one frame, release in the next (a tooltip from a hover-only frame would
    /// sit under the pointer and take the press).
    fn click(
        ctx: &egui::Context,
        v: &GateView,
        at: Pos2,
    ) -> (Option<GateAction>, Vec<Rect>, f32, String) {
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            ctx,
            760.0,
            v,
            vec![egui::Event::PointerMoved(at), press(true)],
        );
        let out = frame(ctx, 760.0, v, vec![press(false)]);
        frame(ctx, 760.0, v, vec![egui::Event::PointerGone]);
        out
    }

    #[test]
    fn clicking_buttons_reports_actions() {
        let run = gate_run(Some(preview()), None);
        let v = gate_view(&run, None, 760.0).expect("gate");
        let ctx = egui::Context::default();
        let (_, rects, _, _) = frame(&ctx, 760.0, &v, vec![]);
        for (i, want) in [GateAction::Approve, GateAction::Reject, GateAction::Inspect]
            .into_iter()
            .enumerate()
        {
            let i = if i == 0 { 0 } else { i + 1 };
            let (act, ..) = click(&ctx, &v, rects[i].center());
            assert_eq!(act, Some(want));
        }
        let sent = GateView {
            approve_sent: true,
            ..v
        };
        let (act, _, _, painted) = click(&ctx, &sent, rects[0].center());
        assert_eq!(act, None, "a sent approval cannot fire twice");
        assert!(painted.contains("Approve sent"));
    }

    /// #982 M7: Deny opens a note and sends it with the refusal; an empty note is allowed.
    #[test]
    fn deny_asks_for_a_note_and_sends_it() {
        let run = gate_run(Some(preview()), None);
        let v = gate_view(&run, None, 760.0).expect("gate");
        let ctx = egui::Context::default();
        let (_, rects, _, _) = frame(&ctx, 760.0, &v, vec![]);
        let (act, _, _, _) = click(&ctx, &v, rects[1].center());
        assert_eq!(act, None, "Deny first asks for the note");
        let (_, _, _, painted) = frame(&ctx, 760.0, &v, vec![]);
        assert!(painted.contains("Deny call"), "the note popup is open");
        frame(
            &ctx,
            760.0,
            &v,
            vec![egui::Event::Text("Read 0x401000 first".into())],
        );
        let at = deny_call_pos(&ctx, &v).expect("a Deny call button");
        let (act, ..) = click(&ctx, &v, at);
        assert_eq!(act, Some(GateAction::Deny("Read 0x401000 first".into())));
        let (_, _, _, painted) = frame(&ctx, 760.0, &v, vec![]);
        assert!(!painted.contains("Deny call"), "the popup closes");
    }

    fn deny_call_pos(ctx: &egui::Context, v: &GateView) -> Option<Pos2> {
        let t = Tokens::default();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 500.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        draw(ui, &t, v);
                    });
            },
        );
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(ts) if ts.galley.text() == "Deny call" => {
                Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
            }
            _ => None,
        })
    }
}
