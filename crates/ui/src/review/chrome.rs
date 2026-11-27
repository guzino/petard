// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Provenance header, derived evidence-backed VerificationBadge, clickable IR & Console
//! evidence deep links, and the Tests & Snapshots accountability strip.

use crate::icons;
use crate::review::feed::{EvidenceFlow, ProjectionViewDto, TestResultItemDto, VerificationBadge};
use crate::review::{ReviewAction, ReviewViewState};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, CornerRadius, CursorIcon, Layout, Pos2, RichText, Stroke, Ui, Vec2,
};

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

    if !view.provenance.rationale.is_empty() {
        let arrow = if state.rationale_open { "v" } else { ">" };
        let preview = if state.rationale_open {
            format!("{arrow} Rationale")
        } else {
            format!("{arrow} {}", truncate_chars(&view.provenance.rationale, 74))
        };
        if ui
            .add(egui::Button::new(RichText::new(preview).size(11.0).color(t.muted)).frame(false))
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

    let resp = ui.add(
        egui::Button::new(RichText::new(label).size(10.5).strong().color(fg))
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(68.0, 20.0)),
    );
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
/// - Snapshots chip + `+ Snap` + `Restore ▾` (disabled while live target attached)
pub fn draw_accountability_strip(
    ui: &mut Ui,
    t: &Tokens,
    view: &ProjectionViewDto,
    state: &mut ReviewViewState,
    live_target_attached: bool,
    actions: &mut Vec<ReviewAction>,
) {
    let sep_y = ui.cursor().top() + 1.0;
    ui.painter().line_segment(
        [
            Pos2::new(ui.max_rect().left(), sep_y),
            Pos2::new(ui.max_rect().right(), sep_y),
        ],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );
    ui.add_space(5.0);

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
                        let (fill, border, fg) = match chip.flow {
                            EvidenceFlow::Logic => (
                                t.purple.gamma_multiply(0.16),
                                t.purple.gamma_multiply(0.60),
                                t.ink,
                            ),
                            EvidenceFlow::Memory => (
                                t.cyan.gamma_multiply(0.14),
                                t.cyan.gamma_multiply(0.60),
                                t.cyan,
                            ),
                        };
                        let resp = ui
                            .add(
                                egui::Button::new(
                                    RichText::new(&chip.label).monospace().size(10.5).color(fg),
                                )
                                .fill(fill)
                                .stroke(Stroke::new(1.0_f32, border))
                                .corner_radius(CornerRadius::same(4))
                                .min_size(Vec2::new(24.0, 19.0)),
                            )
                            .on_hover_text(format!(
                                "{} ({})\nClick to reveal in IR Graph",
                                chip.kind, chip.id
                            ));
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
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
                        let resp = ui
                            .add(
                                egui::Button::new(
                                    RichText::new(label).monospace().size(10.5).color(t.cyan),
                                )
                                .fill(if focused {
                                    t.cyan.gamma_multiply(0.22)
                                } else {
                                    t.bg_elevated
                                })
                                .stroke(Stroke::new(
                                    if focused { 1.5_f32 } else { 1.0_f32 },
                                    if focused {
                                        t.cyan
                                    } else {
                                        t.cyan.gamma_multiply(0.55)
                                    },
                                ))
                                .corner_radius(CornerRadius::same(4))
                                .min_size(Vec2::new(24.0, 19.0)),
                            )
                            .on_hover_text(hover);
                        if focused && std::mem::take(&mut state.scroll_to_evidence) {
                            resp.scroll_to_me(Some(egui::Align::Center));
                        }
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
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
                            resp.context_menu(|ui| {
                                if ui.button("Show in Console").clicked() {
                                    actions.push(ReviewAction::JumpToConsoleOp {
                                        op_id: op.op_id.clone(),
                                        tool: op.tool.clone(),
                                    });
                                    ui.close_menu();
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
    });

    if state.tests_open && !view.tests.is_empty() {
        draw_tests_detail_list(ui, t, view, state);
    }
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
    let arrow = if view.tests.is_empty() {
        ""
    } else if state.tests_open {
        " v"
    } else {
        " >"
    };
    let btn = ui.add(
        egui::Button::new(
            RichText::new(format!("{label}{arrow}"))
                .size(11.0)
                .color(color),
        )
        .frame(false),
    );
    if !view.tests.is_empty() && btn.clicked() {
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
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(toggle).size(10.0).color(t.cyan),
                                        )
                                        .frame(false),
                                    )
                                    .clicked()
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

    let add_snap = ui.add(
        egui::Button::new(RichText::new("+ Snap").size(10.5).color(t.ink))
            .fill(t.bg_elevated)
            .stroke(Stroke::new(1.0_f32, t.border))
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(48.0, 19.0)),
    );
    if add_snap.clicked() {
        state.open_snapshot_form(view.revision);
    }

    let can_restore = snapshot_restore_allowed(!view.snapshots.is_empty(), live_target_attached);
    if !can_restore {
        let tip = if live_target_attached {
            "Detach live target before restoring a snapshot (HTTP 409)"
        } else {
            "No snapshots available to restore"
        };
        ui.add_enabled(
            false,
            egui::Button::new(RichText::new("Restore v").size(10.5).color(t.muted))
                .fill(t.bg_elevated)
                .stroke(Stroke::new(1.0_f32, t.border.gamma_multiply(0.6)))
                .corner_radius(CornerRadius::same(4))
                .min_size(Vec2::new(62.0, 19.0)),
        )
        .on_disabled_hover_text(tip);
    } else {
        ui.menu_button(RichText::new("Restore v").size(10.5).color(t.ink), |ui| {
            for snap in &view.snapshots {
                let item = if snap.note.is_empty() {
                    format!("{} (IR v{})", snap.id, snap.ir_version)
                } else {
                    format!("{} - {}", snap.id, truncate_chars(&snap.note, 36))
                };
                if ui.button(item).clicked() {
                    state.request_restore_confirm(snap.id.clone());
                    ui.close_menu();
                }
            }
        });
    }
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

    const REV3_JSON: &str = include_str!("../../../../fixtures/review/projection-rev3.json");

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
