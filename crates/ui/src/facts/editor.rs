// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Inline Markdown + lossless frontmatter editor, `+ New` creation strip, 409 conflict banner,
//! safe delete confirmation strip, and compiled prompt preview for the Facts tab.
//!
//! All surfaces are borderless matte tonal frames (`#0E1117` / `#11151E`, `Stroke::NONE`) with
//! zero 1 px structural dividers.

use crate::facts::model::{ApplyMode, CompiledFactsDto, FactItemDto, FactKind, LinkMode};
use crate::facts::tools::badge_pill;
use crate::facts::FactsAction;
use crate::theme::Tokens;
use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, RichText, Stroke, Ui, Vec2};
use serde_json::{json, Value};

const INPUT_BG: Color32 = Color32::from_rgb(0x11, 0x15, 0x1E);

/// Per-item dirty draft held in `FactsViewState::drafts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactDraft {
    pub item_id: String,
    pub base_etag: String,
    pub title: String,
    pub precedence: i32,
    pub body: String,
    pub apply_mode: ApplyMode,
    pub description: String,
    pub globs_csv: String,
    pub argument_hint: String,
    pub extra_frontmatter: String,
    original_title: String,
    original_precedence: i32,
    original_body: String,
    original_apply_mode: ApplyMode,
    original_description: String,
    original_globs_csv: String,
    original_argument_hint: String,
}

impl FactDraft {
    pub fn from_item(item: &FactItemDto) -> Self {
        let (apply_mode, description, globs_csv, argument_hint, extra_frontmatter) =
            if let Some(rm) = &item.rule_meta {
                (
                    rm.apply_mode,
                    rm.description.clone(),
                    rm.globs.join(", "),
                    String::new(),
                    rm.extra_frontmatter.clone(),
                )
            } else if let Some(cm) = &item.command_meta {
                (
                    item.apply_mode,
                    cm.description.clone(),
                    String::new(),
                    cm.argument_hint.clone().unwrap_or_default(),
                    cm.extra_frontmatter.clone(),
                )
            } else {
                (
                    item.apply_mode,
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                )
            };

        Self {
            item_id: item.id.clone(),
            base_etag: item.etag.clone(),
            title: item.title.clone(),
            precedence: item.precedence,
            body: item.body.clone(),
            apply_mode,
            description: description.clone(),
            globs_csv: globs_csv.clone(),
            argument_hint: argument_hint.clone(),
            extra_frontmatter,
            original_title: item.title.clone(),
            original_precedence: item.precedence,
            original_body: item.body.clone(),
            original_apply_mode: apply_mode,
            original_description: description,
            original_globs_csv: globs_csv,
            original_argument_hint: argument_hint,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.title != self.original_title
            || self.precedence != self.original_precedence
            || self.body != self.original_body
            || self.apply_mode != self.original_apply_mode
            || self.description != self.original_description
            || self.globs_csv != self.original_globs_csv
            || self.argument_hint != self.original_argument_hint
    }

    pub fn parsed_globs(&self) -> Vec<String> {
        self.globs_csv
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    }

    /// Builds the Section 6 content/frontmatter `PUT /api/facts/items/{id}` JSON payload with
    /// `expected_etag` and lossless `extra_frontmatter` preservation.
    pub fn to_put_payload(&self, kind: FactKind) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("expected_etag".into(), json!(self.base_etag));
        obj.insert("title".into(), json!(self.title.trim()));
        obj.insert("precedence".into(), json!(self.precedence));
        obj.insert("body".into(), json!(self.body));
        match kind {
            FactKind::Rule => {
                obj.insert(
                    "rule_meta".into(),
                    json!({
                        "apply_mode": self.apply_mode,
                        "description": if self.description.trim().is_empty() {
                            Value::Null
                        } else {
                            json!(self.description.trim())
                        },
                        "globs": self.parsed_globs(),
                        "extra_frontmatter": self.extra_frontmatter,
                        "extra_frontmatter_preserved": true,
                    }),
                );
            }
            FactKind::Command | FactKind::Skill => {
                obj.insert(
                    "command_meta".into(),
                    json!({
                        "description": if self.description.trim().is_empty() {
                            Value::Null
                        } else {
                            json!(self.description.trim())
                        },
                        "argument_hint": if self.argument_hint.trim().is_empty() {
                            Value::Null
                        } else {
                            json!(self.argument_hint.trim())
                        },
                        "extra_frontmatter": self.extra_frontmatter,
                    }),
                );
            }
            FactKind::Guideline => {}
        }
        Value::Object(obj)
    }
}

/// 409 Conflict state emitted when `PUT /api/facts/items/{id}` hits `etag_mismatch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictState {
    pub item_id: String,
    pub message: String,
    pub current: Option<FactItemDto>,
}

/// Inline `+ New` item creation form state (`POST /api/facts/items`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFactDraft {
    pub kind: FactKind,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub globs_csv: String,
    pub apply_mode: ApplyMode,
    pub body: String,
}

impl Default for NewFactDraft {
    fn default() -> Self {
        Self {
            kind: FactKind::Rule,
            slug: String::new(),
            title: String::new(),
            description: String::new(),
            globs_csv: String::new(),
            apply_mode: ApplyMode::Always,
            body: String::new(),
        }
    }
}

impl NewFactDraft {
    pub fn can_submit(&self) -> bool {
        !self.slug.trim().is_empty()
    }

    pub fn to_post_payload(&self) -> Value {
        let globs: Vec<String> = self
            .globs_csv
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let mut obj = serde_json::Map::new();
        obj.insert("kind".into(), json!(self.kind));
        obj.insert("target".into(), json!("petard"));
        obj.insert("slug".into(), json!(self.slug.trim()));
        if !self.title.trim().is_empty() {
            obj.insert("title".into(), json!(self.title.trim()));
        }
        if !self.description.trim().is_empty() {
            obj.insert("description".into(), json!(self.description.trim()));
        }
        if self.kind == FactKind::Rule {
            obj.insert("apply_mode".into(), json!(self.apply_mode));
            if !globs.is_empty() {
                obj.insert("globs".into(), json!(globs));
            }
        }
        obj.insert("body".into(), json!(self.body));
        Value::Object(obj)
    }
}

/// Inline safe-delete confirmation state (`DELETE /api/facts/items/{id}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteConfirmState {
    pub item_id: String,
    pub rel_path: String,
    pub etag: String,
    pub link_mode: LinkMode,
}

/// Renders the inline `+ New` creation strip inside the Facts header or top of body.
pub fn draw_new_fact_strip(
    ui: &mut Ui,
    t: &Tokens,
    draft: &mut NewFactDraft,
    submitting: bool,
    actions: &mut Vec<FactsAction>,
) {
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("NEW FACT (.petard/)")
                        .strong()
                        .size(11.0)
                        .color(t.ink),
                );
                for (k, label) in [
                    (FactKind::Guideline, "Guideline"),
                    (FactKind::Rule, "Rule"),
                    (FactKind::Command, "Command"),
                ] {
                    let active = draft.kind == k;
                    let fill = if active {
                        t.purple.gamma_multiply(0.24)
                    } else {
                        t.bg_elevated
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(11.0).color(if active {
                                t.ink
                            } else {
                                t.muted
                            }))
                            .fill(fill)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(0.0, 22.0)),
                        )
                        .clicked()
                    {
                        draft.kind = k;
                    }
                }
            });

            ui.horizontal_wrapped(|ui| {
                tonal_text_field(ui, t, "slug (e.g. rust-safety)", &mut draft.slug, 170.0);
                tonal_text_field(ui, t, "Title (optional)", &mut draft.title, 180.0);
                if draft.kind == FactKind::Rule {
                    egui::ComboBox::from_id_salt("new_fact_apply_mode")
                        .selected_text(
                            RichText::new(draft.apply_mode.label())
                                .size(11.0)
                                .color(t.ink),
                        )
                        .width(126.0)
                        .show_ui(ui, |ui| {
                            for mode in [
                                ApplyMode::Always,
                                ApplyMode::AutoGlob,
                                ApplyMode::AgentRequested,
                                ApplyMode::Manual,
                            ] {
                                ui.selectable_value(&mut draft.apply_mode, mode, mode.label());
                            }
                        });
                }
            });

            if draft.kind == FactKind::Rule {
                ui.horizontal_wrapped(|ui| {
                    tonal_text_field(
                        ui,
                        t,
                        "Globs (comma-separated, e.g. crates/**/*.rs)",
                        &mut draft.globs_csv,
                        240.0,
                    );
                    tonal_text_field(
                        ui,
                        t,
                        "Description (for Agent Requested)",
                        &mut draft.description,
                        220.0,
                    );
                });
            } else if draft.kind == FactKind::Command {
                tonal_text_field(
                    ui,
                    t,
                    "Command description",
                    &mut draft.description,
                    (ui.available_width() - 16.0).clamp(180.0, 380.0),
                );
            }

            tonal_multiline_field(ui, t, "Markdown body...", &mut draft.body, 4);

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        draft.can_submit() && !submitting,
                        egui::Button::new(
                            RichText::new(if submitting { "Creating..." } else { "Create" })
                                .size(11.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(t.purple_deep)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(72.0, 24.0)),
                    )
                    .clicked()
                {
                    actions.push(FactsAction::SubmitNewFact);
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("Cancel").size(11.0).color(t.muted))
                            .fill(t.bg_elevated)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(0.0, 24.0)),
                    )
                    .clicked()
                {
                    actions.push(FactsAction::CancelNewFact);
                }
            });
        });
}

/// Renders the 409 Conflict banner inside the Center Detail Island.
pub fn draw_conflict_banner(
    ui: &mut Ui,
    t: &Tokens,
    conflict: &ConflictState,
    actions: &mut Vec<FactsAction>,
) {
    egui::Frame::NONE
        .fill(t.amber.gamma_multiply(0.16))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                badge_pill(ui, t.amber.gamma_multiply(0.28), t.amber, "409 Conflict");
                ui.label(RichText::new(&conflict.message).size(11.5).color(t.ink));
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Reload Latest")
                                .size(11.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(t.purple_deep)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(0.0, 24.0)),
                    )
                    .clicked()
                {
                    actions.push(FactsAction::ResolveConflictReload(conflict.item_id.clone()));
                }
                if conflict.current.is_some()
                    && ui
                        .add(
                            egui::Button::new(
                                RichText::new("Overwrite with My Draft")
                                    .size(11.0)
                                    .color(t.amber),
                            )
                            .fill(t.bg_elevated)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(0.0, 24.0)),
                        )
                        .clicked()
                {
                    actions.push(FactsAction::ResolveConflictOverwrite(
                        conflict.item_id.clone(),
                    ));
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("Dismiss").size(11.0).color(t.muted))
                            .fill(t.bg_elevated)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(0.0, 24.0)),
                    )
                    .clicked()
                {
                    actions.push(FactsAction::DismissConflict(conflict.item_id.clone()));
                }
            });
        });
}

/// Renders the inline safe-delete confirmation strip (`Unlink` vs `Move to Trash`).
pub fn draw_delete_confirm_strip(
    ui: &mut Ui,
    t: &Tokens,
    confirm: &DeleteConfirmState,
    deleting: bool,
    actions: &mut Vec<FactsAction>,
) {
    egui::Frame::NONE
        .fill(t.danger.gamma_multiply(0.14))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(format!("Remove {}?", confirm.rel_path))
                    .strong()
                    .size(12.0)
                    .color(t.ink),
            );
            ui.label(
                RichText::new(if confirm.link_mode == LinkMode::Linked {
                    "Unlink removes it from Petard only (keeps repo file). Move to Trash moves the file into .petard/trash/."
                } else {
                    "Move to Trash safely moves this file into .petard/trash/."
                })
                .size(11.0)
                .color(t.muted),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if confirm.link_mode == LinkMode::Linked
                    && ui
                        .add_enabled(
                            !deleting,
                            egui::Button::new(
                                RichText::new("Unlink Only").size(11.0).color(t.ink),
                            )
                            .fill(t.bg_elevated)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(0.0, 24.0)),
                        )
                        .clicked()
                {
                    actions.push(FactsAction::ConfirmDeleteItem {
                        id: confirm.item_id.clone(),
                        mode: "unlink".into(),
                        expected_etag: None,
                    });
                }
                if ui
                    .add_enabled(
                        !deleting,
                        egui::Button::new(
                            RichText::new(if deleting {
                                "Deleting..."
                            } else {
                                "Move to Trash"
                            })
                            .size(11.0)
                            .strong()
                            .color(Color32::WHITE),
                        )
                        .fill(t.danger)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(0.0, 24.0)),
                    )
                    .clicked()
                {
                    actions.push(FactsAction::ConfirmDeleteItem {
                        id: confirm.item_id.clone(),
                        mode: "delete_file".into(),
                        expected_etag: Some(confirm.etag.clone()),
                    });
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("Cancel").size(11.0).color(t.muted))
                            .fill(t.bg_elevated)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(0.0, 24.0)),
                    )
                    .clicked()
                {
                    actions.push(FactsAction::CancelDelete);
                }
            });
        });
}

/// Renders the structured frontmatter controls + multiline Markdown editor for a Fact item.
pub fn draw_item_editor(
    ui: &mut Ui,
    t: &Tokens,
    item: &FactItemDto,
    draft: &mut FactDraft,
    saving: bool,
    actions: &mut Vec<FactsAction>,
) {
    let dirty = draft.is_dirty();

    // Structured metadata & frontmatter editor card (borderless tonal inset).
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Title").size(11.0).color(t.muted));
                tonal_text_field(ui, t, "Title", &mut draft.title, 180.0);

                ui.label(RichText::new("Precedence").size(11.0).color(t.muted));
                ui.add(
                    egui::DragValue::new(&mut draft.precedence)
                        .speed(1)
                        .range(0..=999),
                );

                if item.kind == FactKind::Rule {
                    ui.label(RichText::new("Apply").size(11.0).color(t.muted));
                    egui::ComboBox::from_id_salt(("edit_rule_apply", &item.id))
                        .selected_text(
                            RichText::new(draft.apply_mode.label())
                                .size(11.0)
                                .color(t.ink),
                        )
                        .width(126.0)
                        .show_ui(ui, |ui| {
                            for mode in [
                                ApplyMode::Always,
                                ApplyMode::AutoGlob,
                                ApplyMode::AgentRequested,
                                ApplyMode::Manual,
                            ] {
                                ui.selectable_value(&mut draft.apply_mode, mode, mode.label());
                            }
                        });
                }
            });

            if item.kind == FactKind::Rule {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Globs").size(11.0).color(t.muted));
                    tonal_text_field(
                        ui,
                        t,
                        "crates/**/*.rs, src/**/*.ts",
                        &mut draft.globs_csv,
                        220.0,
                    );
                    ui.label(RichText::new("Description").size(11.0).color(t.muted));
                    tonal_text_field(ui, t, "Rule description", &mut draft.description, 220.0);
                });
            } else if matches!(item.kind, FactKind::Command | FactKind::Skill) {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Description").size(11.0).color(t.muted));
                    tonal_text_field(ui, t, "Command description", &mut draft.description, 220.0);
                    ui.label(RichText::new("Args hint").size(11.0).color(t.muted));
                    tonal_text_field(ui, t, "<arg>", &mut draft.argument_hint, 140.0);
                });
            }

            if !draft.extra_frontmatter.is_empty() {
                badge_pill(
                    ui,
                    t.cyan.gamma_multiply(0.14),
                    t.cyan,
                    "Unknown frontmatter keys preserved losslessly",
                );
            }
        });

    ui.add_space(6.0);
    tonal_multiline_field(ui, t, "Markdown body...", &mut draft.body, 14);

    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if ui
            .add_enabled(
                dirty && !saving,
                egui::Button::new(
                    RichText::new(if saving { "Saving..." } else { "Save (Ctrl+S)" })
                        .size(11.0)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(t.purple_deep)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(96.0, 24.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::SaveDraft(item.id.clone()));
        }
        if ui
            .add_enabled(
                !saving,
                egui::Button::new(
                    RichText::new(if dirty { "Discard (Esc)" } else { "Done (Esc)" })
                        .size(11.0)
                        .color(t.muted),
                )
                .fill(t.bg_elevated)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(0.0, 24.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::DiscardDraft(item.id.clone()));
        }
        if dirty {
            badge_pill(ui, t.amber.gamma_multiply(0.18), t.amber, "Unsaved changes");
        }
    });
}

/// Renders the Compiled Prompt Preview panel backed by `GET /api/facts/compiled`.
pub fn draw_compiled_preview_panel(
    ui: &mut Ui,
    t: &Tokens,
    paths_input: &mut String,
    compiled: Option<&CompiledFactsDto>,
    loading: bool,
    error: Option<&str>,
    actions: &mut Vec<FactsAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        ui.label(
            RichText::new("COMPILED PROMPT PREVIEW")
                .strong()
                .size(12.5)
                .color(t.ink),
        );
        tonal_text_field(
            ui,
            t,
            "Simulate paths (e.g. crates/ui/src/main.rs)",
            paths_input,
            240.0,
        );
        if ui
            .add_enabled(
                !loading,
                egui::Button::new(
                    RichText::new(if loading { "Loading..." } else { "Refresh" })
                        .size(11.0)
                        .color(t.ink),
                )
                .fill(t.bg_elevated)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(0.0, 24.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::RefreshCompiledPreview);
        }
        if ui
            .add(
                egui::Button::new(RichText::new("Close (Esc)").size(11.0).color(t.muted))
                    .fill(t.bg_elevated)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(0.0, 24.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::CloseCompiledPreview);
        }
    });

    ui.add_space(6.0);
    if let Some(err) = error {
        egui::Frame::NONE
            .fill(t.amber.gamma_multiply(0.14))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(err).size(11.5).color(t.amber));
            });
        return;
    }

    let Some(c) = compiled else {
        ui.label(
            RichText::new(if loading {
                "Fetching compiled prompt from /api/facts/compiled..."
            } else {
                "Click Refresh to fetch the exact compiled prompt section."
            })
            .size(12.0)
            .color(t.muted),
        );
        return;
    };

    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                badge_pill(
                    ui,
                    t.bg_elevated,
                    t.ink,
                    &format!("{} / {} chars", c.always_chars, c.budget_chars),
                );
                badge_pill(
                    ui,
                    t.bg_elevated,
                    t.muted,
                    &format!("~{} tok", c.token_estimate),
                );
                badge_pill(
                    ui,
                    t.ok.gamma_multiply(0.16),
                    t.ok,
                    &format!("{} included", c.included_ids.len()),
                );
                if !c.demoted_ids.is_empty() {
                    badge_pill(
                        ui,
                        t.amber.gamma_multiply(0.18),
                        t.amber,
                        &format!("{} demoted", c.demoted_ids.len()),
                    );
                }
            });
        });

    ui.add_space(6.0);
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let text = if c.system_section.is_empty() {
                "(No always-on Facts included in compiled prompt)"
            } else {
                &c.system_section
            };
            ui.add(
                egui::Label::new(RichText::new(text).monospace().size(11.5).color(t.ink)).wrap(),
            );
        });
}

fn tonal_text_field(ui: &mut Ui, t: &Tokens, hint: &str, value: &mut String, width: f32) {
    egui::Frame::NONE
        .fill(INPUT_BG)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.add_sized(
                Vec2::new(width.max(80.0), 18.0),
                egui::TextEdit::singleline(value)
                    .frame(false)
                    .font(FontId::proportional(11.5))
                    .text_color(t.ink)
                    .hint_text(RichText::new(hint).size(11.5).color(t.muted)),
            );
        });
}

fn tonal_multiline_field(
    ui: &mut Ui,
    t: &Tokens,
    hint: &str,
    value: &mut String,
    desired_rows: usize,
) {
    egui::Frame::NONE
        .fill(INPUT_BG)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                egui::TextEdit::multiline(value)
                    .frame(false)
                    .desired_width(f32::INFINITY)
                    .desired_rows(desired_rows)
                    .font(FontId::monospace(12.0))
                    .text_color(t.ink)
                    .hint_text(RichText::new(hint).size(12.0).color(t.muted)),
            );
        });
}
