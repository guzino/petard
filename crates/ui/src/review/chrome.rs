// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Provenance header, derived evidence-backed VerificationBadge, clickable IR & Console
//! evidence deep links, and the Tests & Snapshots accountability strip.

use crate::chat::palette::VIOLET_TEXT;
use crate::icons;
use crate::review::feed::{EvidenceFlow, ProjectionViewDto, TestResultItemDto, VerificationBadge};
use crate::review::{themed_menu_button, ReviewAction, ReviewViewState};
use crate::shell::{
    paint_control_border, themed_ghost_button, themed_secondary_button, themed_selectable,
    CONTROL_BG, CONTROL_HOVER_BG, CONTROL_RADIUS,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Layout, Margin, Response, RichText,
    Sense, Stroke, Ui, Vec2,
};

/// Height of the compact evidence deep-link chips (same as `themed_icon_button`).
pub const EVIDENCE_CHIP_H: f32 = 22.0;

/// Returns `true` when a test ran on an older tree hash (or is explicitly marked stale).
pub fn is_test_stale(test: &TestResultItemDto, view: &ProjectionViewDto) -> bool {
    if test.stale {
        return true;
    }
    if !view.tree_hash.is_empty() && !test.tree_hash.is_empty() {
        return test.tree_hash != view.tree_hash;
    }
    test.rev < view.revision
}

/// Derives the evidence-backed `VerificationBadge` and human-readable basis string directly from
/// recorded tests, tree hashes, and live proof (never an arbitrary LLM percentage).
pub fn derive_verification(view: &ProjectionViewDto) -> (VerificationBadge, String) {
    let mut fresh_pass = 0usize;
    let mut fresh_fail = 0usize;
    let mut stale_count = 0usize;
    let mut latest_stale_rev = 0u32;

    for test in &view.tests {
        if is_test_stale(test, view) {
            stale_count += 1;
            latest_stale_rev = latest_stale_rev.max(test.rev);
        } else if test.result.eq_ignore_ascii_case("fail") {
            fresh_fail += 1;
        } else {
            fresh_pass += 1;
        }
    }

    if fresh_fail > 0 {
        return (
            VerificationBadge::Failing,
            format!(
                "{fresh_fail} failing test(s) on rev {} ({fresh_pass} passing)",
                view.revision
            ),
        );
    }

    if fresh_pass > 0 {
        let basis = if !view.provenance.verification_basis.is_empty() {
            view.provenance.verification_basis.clone()
        } else if stale_count > 0 {
            format!(
                "{fresh_pass}/{fresh_pass} tests passing on rev {} ({stale_count} older test stale)",
                view.revision
            )
        } else {
            format!(
                "{fresh_pass}/{fresh_pass} tests passing on rev {}",
                view.revision
            )
        };
        return (VerificationBadge::Verified, basis);
    }

    if stale_count > 0 {
        return (
            VerificationBadge::Stale,
            format!("Stale - {stale_count} test(s) last ran on rev {latest_stale_rev}"),
        );
    }

    if !view.provenance.evidence_ops.is_empty()
        && view.provenance.verification == VerificationBadge::Verified
    {
        let basis = if !view.provenance.verification_basis.is_empty() {
            view.provenance.verification_basis.clone()
        } else {
            format!(
                "Live proof ({} op(s)) on rev {}",
                view.provenance.evidence_ops.len(),
                view.revision
            )
        };
        return (VerificationBadge::Verified, basis);
    }

    (
        VerificationBadge::Unverified,
        format!("No tests recorded on rev {} yet", view.revision),
    )
}

/// Renders the provenance summary, derived `VerificationBadge` pill (with model confidence in
/// tooltip only), and expandable rationale directly under the Review header.
pub fn draw_provenance_header(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
) {
    let (badge, basis) = derive_verification(view);

    ui.horizontal(|ui| {
        let summary = if view.provenance.summary.is_empty() {
            format!("{} file(s) changed", view.stats.files)
        } else {
            view.provenance.summary.clone()
        };
        let pill_reserve = 92.0;
        let max_sum_w = (ui.available_width() - pill_reserve).max(100.0);
        ui.add_sized(
            Vec2::new(max_sum_w, 18.0),
            egui::Label::new(RichText::new(summary).size(12.0).color(t.ink)).truncate(),
        );

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            draw_verification_pill(
                ui,
                t,
                badge,
                &basis,
                view.provenance.model_confidence.as_deref(),
            );
        });
    });

    if let Some(res) = view
        .provenance
        .resolution
        .as_ref()
        .filter(|r| !r.cause.trim().is_empty())
    {
        draw_resolution(ui, t, res, state);
    }

    if !view.provenance.rationale.is_empty() {
        let preview = if state.rationale_open {
            "Rationale".to_string()
        } else {
            truncate_chars(&view.provenance.rationale, 74)
        };
        if icons::disclosure_button(
            ui,
            state.rationale_open,
            RichText::new(preview).size(11.0).color(t.muted),
            t.muted,
            t.ink,
        )
        .clicked()
        {
            state.rationale_open = !state.rationale_open;
        }
        if state.rationale_open {
            egui::ScrollArea::vertical()
                .id_salt("review_rationale_scroll")
                .max_height(88.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(&view.provenance.rationale)
                            .size(11.5)
                            .color(t.muted),
                    );
                    if !basis.is_empty() {
                        ui.label(
                            RichText::new(format!("Basis: {basis}"))
                                .monospace()
                                .size(10.5)
                                .color(t.muted.gamma_multiply(0.9)),
                        );
                    }
                });
        }
    }
}

/// The agent's resolution, first under the summary: cause and ground truth always
/// shown; the measurements and rejected hypotheses behind a disclosure, wrapped to the
/// dock width, at most [`RESOLUTION_ROWS`] per list (the copy button has them all).
fn draw_resolution(
    ui: &mut Ui,
    t: &Tokens,
    res: &super::feed::ResolutionDto,
    state: &mut ReviewViewState,
) {
    let row = |ui: &mut Ui, label: &str, text: &str| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(RichText::new(label).size(10.5).strong().color(t.muted));
            ui.label(RichText::new(text.trim()).size(11.5).color(t.ink));
        });
    };
    row(ui, "Cause", &res.cause);
    if !res.ground_truth.trim().is_empty() {
        row(ui, "Ground truth", &res.ground_truth);
    }
    let measured = res.before_after.len();
    let ruled = res.ruled_out.len();
    if measured + ruled == 0 && res.notes.trim().is_empty() {
        return;
    }
    let preview = format!(
        "Evidence: {} before/after, {} ruled out{}",
        measured,
        ruled,
        if res.notes.trim().is_empty() {
            ""
        } else {
            ", notes"
        }
    );
    ui.horizontal(|ui| {
        if icons::disclosure_button(
            ui,
            state.resolution_open,
            RichText::new(preview).size(11.0).color(t.muted),
            t.muted,
            t.ink,
        )
        .clicked()
        {
            state.resolution_open = !state.resolution_open;
        }
        if crate::shell::themed_icon_button(ui, t, "Copy resolution", true, |p, c, col| {
            crate::chat::palette::paint_glyph_icon(p, c, crate::chat::palette::GlyphIcon::Copy, col)
        })
        .clicked()
        {
            ui.ctx().copy_text(resolution_markdown(res));
        }
    });
    if !state.resolution_open {
        return;
    }
    let list = |ui: &mut Ui, title: &str, items: &[String]| {
        if items.is_empty() {
            return;
        }
        ui.label(RichText::new(title).size(10.5).strong().color(t.muted));
        for item in items.iter().take(RESOLUTION_ROWS) {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("- {}", item.trim()))
                        .size(11.0)
                        .color(t.ink),
                )
                .wrap(),
            );
        }
        if items.len() > RESOLUTION_ROWS {
            ui.label(
                RichText::new(format!(
                    "+{} more (copy to read all)",
                    items.len() - RESOLUTION_ROWS
                ))
                .size(10.5)
                .color(t.muted),
            );
        }
    };
    list(ui, "Before / after", &res.before_after);
    list(ui, "Ruled out", &res.ruled_out);
    if !res.notes.trim().is_empty() {
        ui.label(RichText::new("Notes").size(10.5).strong().color(t.muted));
        ui.add(egui::Label::new(RichText::new(res.notes.trim()).size(11.0).color(t.muted)).wrap());
    }
}

/// Rows shown per resolution list in the header before "+N more".
const RESOLUTION_ROWS: usize = 4;

/// Full resolution as markdown, for the copy button.
fn resolution_markdown(res: &super::feed::ResolutionDto) -> String {
    let mut out = format!(
        "**Cause:** {}\n\n**Ground truth:** {}\n",
        res.cause.trim(),
        res.ground_truth.trim()
    );
    for (title, items) in [
        ("Before / after", &res.before_after),
        ("Ruled out", &res.ruled_out),
    ] {
        if !items.is_empty() {
            out.push_str(&format!("\n**{title}:**\n"));
            for item in items {
                out.push_str(&format!("- {}\n", item.trim()));
            }
        }
    }
    if !res.notes.trim().is_empty() {
        out.push_str(&format!("\n**Notes:** {}\n", res.notes.trim()));
    }
    out
}

fn draw_verification_pill(
    ui: &mut Ui,
    t: &Tokens,
    badge: VerificationBadge,
    basis: &str,
    model_confidence: Option<&str>,
) {
    let (label, fill, border, fg) = match badge {
        VerificationBadge::Verified => (
            format!("Verified {}", icons::APPROVE),
            t.ok.gamma_multiply(0.18),
            t.ok.gamma_multiply(0.55),
            t.ok,
        ),
        VerificationBadge::Failing => (
            "Failing".to_string(),
            t.danger.gamma_multiply(0.20),
            t.danger.gamma_multiply(0.65),
            t.danger,
        ),
        VerificationBadge::Stale => (
            "Stale".to_string(),
            t.amber.gamma_multiply(0.18),
            t.amber.gamma_multiply(0.60),
            t.amber,
        ),
        VerificationBadge::Unverified => {
            ("Unverified".to_string(), t.bg_elevated, t.border, t.muted)
        }
    };

    let resp = egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.set_min_width(52.0);
            ui.label(RichText::new(label).size(10.5).strong().color(fg));
        })
        .response;
    let mut tip = basis.to_string();
    if let Some(mc) = model_confidence.filter(|s| !s.trim().is_empty()) {
        if !tip.is_empty() {
            tip.push_str("\n\n");
        }
        tip.push_str("Agent note: ");
        tip.push_str(mc);
    }
    if !tip.is_empty() {
        resp.on_hover_text(tip);
    }
}

/// Renders the flat accountability strip above the sticky Steer Bar:
/// - Clickable IR (purple logic / cyan memory) & Console op (cyan) evidence chips
/// - Tests summary + expandable test list (with stale rev tags & failure details)
/// - Snapshots chip + `+ Snap` + `Restore` (disabled while live target attached)
pub fn draw_accountability_strip(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    live_target_attached: bool,
    actions: &mut Vec<ReviewAction>,
) {
    // Row 1: Evidence deep-link chips (IR + Console ops), bounded so wrapped rows cannot clip Steer.
    if !view.provenance.ir_node_ids.is_empty() || !view.provenance.evidence_ops.is_empty() {
        egui::ScrollArea::vertical()
            .id_salt("review_evidence_chips_scroll")
            .max_height(56.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 3.0);
                    ui.label(RichText::new("Evidence:").size(10.5).color(t.muted));

                    for chip in &view.provenance.ir_node_ids {
                        let fg = match chip.flow {
                            EvidenceFlow::Logic => VIOLET_TEXT,
                            EvidenceFlow::Memory => t.cyan,
                        };
                        let focused = state
                            .focused_evidence
                            .as_ref()
                            .is_some_and(|(_, id)| *id == chip.id);
                        let resp = evidence_chip(ui, &chip.label, fg, focused).on_hover_text(
                            format!("{} ({})\nClick to reveal in IR Graph", chip.kind, chip.id),
                        );
                        if focused && std::mem::take(&mut state.scroll_to_evidence) {
                            resp.scroll_to_me(Some(egui::Align::Center));
                        }
                        if resp.clicked() {
                            actions.push(ReviewAction::JumpToIrNode(chip.id.clone()));
                        }
                    }

                    for op in &view.provenance.evidence_ops {
                        let is_mem_op = crate::memory::feed::is_memory_evidence_tool(&op.tool);
                        let focused = state
                            .focused_evidence
                            .as_ref()
                            .is_some_and(|(_, id)| *id == op.op_id);
                        let label = format!("{} {}", op.op_id, op.tool);
                        let hover = if is_mem_op {
                            format!(
                                "{}\nClick to inspect in Memory (right-click: Show in Console)",
                                op.summary
                            )
                        } else {
                            format!("{}\nClick to jump to op in Console", op.summary)
                        };
                        let resp = evidence_chip(ui, &label, t.cyan, focused).on_hover_text(hover);
                        if focused && std::mem::take(&mut state.scroll_to_evidence) {
                            resp.scroll_to_me(Some(egui::Align::Center));
                        }
                        if resp.clicked() {
                            if is_mem_op {
                                actions.push(ReviewAction::JumpToMemoryOp {
                                    op_id: op.op_id.clone(),
                                    tool: op.tool.clone(),
                                    summary: op.summary.clone(),
                                });
                            } else {
                                actions.push(ReviewAction::JumpToConsoleOp {
                                    op_id: op.op_id.clone(),
                                    tool: op.tool.clone(),
                                });
                            }
                        }
                        if is_mem_op {
                            crate::shell::themed_context_menu(&resp, |ui| {
                                if crate::shell::themed_menu_item(
                                    ui,
                                    t,
                                    crate::shell::MenuItem::new("Show in Console"),
                                ) {
                                    actions.push(ReviewAction::JumpToConsoleOp {
                                        op_id: op.op_id.clone(),
                                        tool: op.tool.clone(),
                                    });
                                }
                            });
                        }
                    }
                });
            });
        ui.add_space(4.0);
    }

    // Row 2: Tests & Snapshots compact strip.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);

        draw_tests_summary_toggle(ui, t, view, state);
        ui.label(RichText::new("·").size(11.0).color(t.border));
        draw_snapshots_controls(ui, t, view, state, live_target_attached);
        if let Some((text, tip, warn)) = skipped_note(view) {
            ui.label(RichText::new("·").size(11.0).color(t.border));
            let color = if warn { t.amber } else { t.muted };
            icons::status_dot(ui, color);
            ui.label(RichText::new(text).size(11.0).color(color))
                .on_hover_text(tip);
        }
    });

    if state.tests_open && !view.tests.is_empty() {
        draw_tests_detail_list(ui, t, view, state);
    }
}

/// The accountability strip's note on paths the review left out under build-output
/// names (#987): `(text, hover tip, warn)`. `warn` when the working tree has changes
/// there the review does not show, so the evidence was built with unreviewed changes.
pub fn skipped_note(view: &ProjectionViewDto) -> Option<(String, String, bool)> {
    let skipped = &view.skipped;
    if skipped.is_empty() {
        return None;
    }
    let n = skipped.count;
    let plural = if n == 1 { "" } else { "s" };
    // Short, so the strip does not wrap in a narrow dock (#1011); the tip says the rest.
    // A git project's skipped paths always flag the evidence, so a note without the flag
    // is a project without git.
    let (text, lead) = if skipped.unreviewed_changes {
        (
            format!("Unreviewed changes: {n} skipped"),
            "Built with unreviewed changes. Untracked files and links under build-output \
folders (build/, target/, node_modules/, ...), or untracked links that leave the project, \
are not in this review, and a build or test may have read them. List them in .gitignore \
and commit it if they are build output, or add them to git if they are source:",
        )
    } else {
        (
            format!("Skipped {n} build folder{plural}"),
            "This project has no git repository, so build-output folders (build/, target/, \
node_modules/, ...) are left out of the review whole:",
        )
    };
    let mut tip = String::from(lead);
    for path in &skipped.sample {
        tip.push_str("\n  ");
        tip.push_str(path);
    }
    if n > skipped.sample.len() {
        tip.push_str(&format!("\n  ... and {} more", n - skipped.sample.len()));
    }
    Some((text, tip, skipped.unreviewed_changes))
}

fn draw_tests_summary_toggle(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
) {
    let mut fresh_pass = 0usize;
    let mut fresh_fail = 0usize;
    let mut stale = 0usize;
    let mut stale_rev = 0u32;

    for test in &view.tests {
        if is_test_stale(test, view) {
            stale += 1;
            stale_rev = stale_rev.max(test.rev);
        } else if test.result.eq_ignore_ascii_case("fail") {
            fresh_fail += 1;
        } else {
            fresh_pass += 1;
        }
    }

    let (dot, label, color) = if view.tests.is_empty() {
        (t.muted, "Tests: none".to_string(), t.muted)
    } else if fresh_fail > 0 {
        (
            t.danger,
            format!("Tests: {fresh_fail} fail · {fresh_pass} pass"),
            t.danger,
        )
    } else if fresh_pass > 0 && stale > 0 {
        (
            t.ok,
            format!("Tests: {fresh_pass}/{fresh_pass} pass · {stale} stale"),
            t.ok,
        )
    } else if fresh_pass > 0 {
        (t.ok, format!("Tests: {fresh_pass}/{fresh_pass} pass"), t.ok)
    } else {
        (
            t.amber,
            format!("Tests: Stale (ran on rev {stale_rev})"),
            t.amber,
        )
    };

    icons::status_dot(ui, dot);
    if view.tests.is_empty() {
        ui.label(RichText::new(label).size(11.0).color(color));
    } else if icons::disclosure_button(
        ui,
        state.tests_open,
        RichText::new(label).size(11.0).color(color),
        color,
        t.ink,
    )
    .clicked()
    {
        state.tests_open = !state.tests_open;
    }
}

fn draw_tests_detail_list(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
) {
    ui.add_space(3.0);
    egui::Frame::NONE
        .fill(t.bg_elevated)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::vertical()
                .id_salt("review_tests_detail_scroll")
                .max_height(132.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for test in &view.tests {
                        let stale = is_test_stale(test, view);
                        let failed = test.result.eq_ignore_ascii_case("fail");
                        let (badge, badge_color) = if stale {
                            (format!("STALE (ran on rev {})", test.rev), t.muted)
                        } else if failed {
                            ("FAIL".to_string(), t.danger)
                        } else {
                            ("PASS".to_string(), t.ok)
                        };

                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(&badge)
                                    .monospace()
                                    .size(10.0)
                                    .strong()
                                    .color(badge_color),
                            );
                            ui.label(
                                RichText::new(&test.name)
                                    .monospace()
                                    .size(11.0)
                                    .color(if stale { t.muted } else { t.ink }),
                            );
                            if !test.source.is_empty() {
                                ui.label(
                                    RichText::new(format!("[{}]", test.source))
                                        .monospace()
                                        .size(10.0)
                                        .color(t.muted),
                                );
                            }
                            if test.detail.is_some() {
                                let expanded = state.expanded_test_ids.contains(&test.id) || failed;
                                let toggle = if expanded { "hide" } else { "detail" };
                                if themed_ghost_button(ui, t, toggle, true).clicked()
                                    && !state.expanded_test_ids.remove(&test.id)
                                {
                                    state.expanded_test_ids.insert(test.id.clone());
                                }
                            }
                        });

                        if let Some(detail) = test.detail.as_deref() {
                            if failed || state.expanded_test_ids.contains(&test.id) {
                                ui.label(
                                    RichText::new(format!("  {detail}"))
                                        .monospace()
                                        .size(10.5)
                                        .color(if failed { t.danger } else { t.muted }),
                                );
                            }
                        }
                    }
                });
        });
}

fn draw_snapshots_controls(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    live_target_attached: bool,
) {
    let latest_label = view
        .snapshots
        .first()
        .map(|s| format!("Snap: {}", s.id))
        .unwrap_or_else(|| "Snap: none".to_string());
    ui.label(
        RichText::new(latest_label)
            .monospace()
            .size(10.5)
            .color(t.muted),
    );

    // `+ Snap` and `Restore` wrap together as one pair rather than leaving Restore alone.
    if ui.available_size_before_wrap().x < snapshot_buttons_width(ui) {
        ui.end_row();
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        draw_snapshot_buttons(ui, t, view, state, live_target_attached);
    });
}

/// Width of `+ Snap` and `Restore` side by side (kit button: text + 24 pt, + 16 pt icon).
fn snapshot_buttons_width(ui: &Ui) -> f32 {
    let text_w = |s: &str| {
        ui.fonts(|f| {
            f.layout_no_wrap(s.to_string(), FontId::proportional(12.5), Color32::WHITE)
                .size()
                .x
        })
    };
    (text_w("Snap") + 24.0 + 16.0) + 6.0 + (text_w("Restore") + 24.0)
}

fn draw_snapshot_buttons(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    live_target_attached: bool,
) {
    if crate::shell::themed_button_with_icon(
        ui,
        t,
        Some(crate::shell::KitIcon::Plus),
        "Snap",
        crate::shell::ButtonVariant::Secondary,
        true,
    )
    .clicked()
    {
        state.open_snapshot_form(view.revision);
    }

    let can_restore = snapshot_restore_allowed(!view.snapshots.is_empty(), live_target_attached);
    if !can_restore {
        let tip = if live_target_attached {
            "Detach live target before restoring a snapshot (HTTP 409)"
        } else {
            "No snapshots available to restore"
        };
        themed_secondary_button(ui, t, "Restore", false).on_hover_text(tip);
    } else {
        themed_menu_button(ui, t, "review_snapshot_restore", "Restore", true, |ui| {
            for snap in &view.snapshots {
                let item = if snap.note.is_empty() {
                    format!("{} (IR v{})", snap.id, snap.ir_version)
                } else {
                    format!("{} - {}", snap.id, truncate_chars(&snap.note, 36))
                };
                if themed_selectable(ui, t, false, &item, true).clicked() {
                    state.request_restore_confirm(snap.id.clone());
                }
            }
        });
    }
}

/// Compact evidence deep-link chip in the control language: control fill, 1 pt control border
/// (violet when `focused`), monospace label tinted by evidence flow.
fn evidence_chip(ui: &mut Ui, label: &str, fg: Color32, focused: bool) -> Response {
    let galley = ui.fonts(|f| f.layout_no_wrap(label.to_string(), FontId::monospace(10.5), fg));
    let size = Vec2::new((galley.size().x + 16.0).max(24.0), EVIDENCE_CHIP_H);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered {
            CONTROL_HOVER_BG
        } else {
            CONTROL_BG
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(CONTROL_RADIUS), fill);
        paint_control_border(ui, rect, hovered, focused || resp.has_focus());
        let text_pos = rect.center() - galley.size() * 0.5;
        ui.painter().galley(text_pos, galley, fg);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Pure guard: snapshot restore is blocked while a live debuggee target is attached or when no
/// snapshots exist.
pub fn snapshot_restore_allowed(has_snapshots: bool, live_target_attached: bool) -> bool {
    has_snapshots && !live_target_attached
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::feed::SkippedPathsDto;

    const REV3_JSON: &str = include_str!("../../../../fixtures/review/projection-rev3.json");

    /// #987: the strip names what the review left out under build-output names, and
    /// warns when the evidence was built with unreviewed changes there.
    #[test]
    fn skipped_build_output_paths_are_noted() {
        let mut view: ProjectionViewDto = serde_json::from_str(REV3_JSON).unwrap();
        assert_eq!(skipped_note(&view), None);

        let git: ProjectionViewDto = serde_json::from_value(serde_json::json!({
            "project_id": "p1",
            "skipped": {
                "count": 2,
                "sample": ["sub/build/gen.c"],
                "unreviewed_changes": true,
            },
        }))
        .unwrap();
        view.skipped = git.skipped;
        let (text, tip, warn) = skipped_note(&view).unwrap();
        assert_eq!(text, "Unreviewed changes: 2 skipped");
        // Short enough to sit on the strip of a 380 pt dock without wrapping (#1011).
        assert!(text.chars().count() <= 32, "{text}");
        assert!(tip.starts_with("Built with unreviewed changes."), "{tip}");
        assert!(warn);
        assert!(
            tip.contains("sub/build/gen.c") && tip.contains("and 1 more"),
            "{tip}"
        );

        view.skipped = SkippedPathsDto {
            count: 1,
            sample: vec!["target".into()],
            dirs: true,
            unreviewed_changes: false,
        };
        let (text, tip, warn) = skipped_note(&view).unwrap();
        assert_eq!(text, "Skipped 1 build folder");
        assert!(!warn);
        assert!(
            tip.contains("no git repository") && tip.ends_with("\n  target"),
            "{tip}"
        );
    }

    #[test]
    fn verification_badge_derives_all_four_states_from_evidence() {
        let mut view: ProjectionViewDto =
            serde_json::from_str(REV3_JSON).expect("parse projection-rev3.json");

        // 1. Verified: 2 fresh passing tests on rev 3 tree_hash + 1 older stale test.
        let (badge, basis) = derive_verification(&view);
        assert_eq!(badge, VerificationBadge::Verified);
        assert!(!basis.is_empty());

        // 2. Failing: any failing test on current tree overrides everything.
        view.tests[0].result = "fail".into();
        let (badge, basis) = derive_verification(&view);
        assert_eq!(badge, VerificationBadge::Failing);
        assert!(basis.contains("failing"));

        // 3. Stale: only tests from an older tree_hash remain.
        view.tests.retain(|t| t.rev == 2);
        let (badge, basis) = derive_verification(&view);
        assert_eq!(badge, VerificationBadge::Stale);
        assert!(basis.contains("rev 2"));

        // 4. Unverified: no tests and no live-verified proof.
        view.tests.clear();
        view.provenance.evidence_ops.clear();
        view.provenance.verification = VerificationBadge::Unverified;
        let (badge, _) = derive_verification(&view);
        assert_eq!(badge, VerificationBadge::Unverified);
    }

    #[test]
    fn resolution_copy_holds_every_row() {
        let res = super::super::feed::ResolutionDto {
            cause: "c".into(),
            ground_truth: "g".into(),
            before_after: (1..=9).map(|i| format!("row {i}")).collect(),
            ruled_out: vec!["threads".into()],
            notes: "n".into(),
        };
        let md = resolution_markdown(&res);
        assert!(md.starts_with(
            "**Cause:** c

**Ground truth:** g
"
        ));
        for i in 1..=9 {
            assert!(
                md.contains(&format!(
                    "- row {i}
"
                )),
                "{md}"
            );
        }
        assert!(md.contains(
            "**Ruled out:**
- threads
"
        ));
        assert!(md.ends_with(
            "**Notes:** n
"
        ));
    }

    #[test]
    fn snapshot_restore_guard_blocks_when_live_target_attached() {
        assert!(!snapshot_restore_allowed(true, true));
        assert!(!snapshot_restore_allowed(false, false));
        assert!(snapshot_restore_allowed(true, false));
    }

    #[test]
    fn memory_evidence_ops_route_to_memory_while_non_memory_ops_stay_on_console() {
        use crate::memory::feed::is_memory_evidence_tool;
        assert!(is_memory_evidence_tool("read_memory"));
        assert!(is_memory_evidence_tool("write_memory"));
        assert!(!is_memory_evidence_tool("run_tests"));
        assert!(!is_memory_evidence_tool("apply_patch"));
    }
}
