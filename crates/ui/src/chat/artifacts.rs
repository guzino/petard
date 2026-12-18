// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Rich inline turn artifacts (Diff Cards, Image/SVG Cards) and Console/Build/Test strips
//! synthesized from a turn's `tool_steps`.
//!
//! Styled strictly in the borderless Flat Obsidian-Neon language (`SURFACE_1` cards, `#0B0D13`
//! inset code/image wells, semantic flat pills, responsive 2-column grid `1.35fr 1fr`).

use super::client::ChatToolStep;
use super::palette;
use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, CursorIcon, FontId, Frame, Pos2, Rect, RichText,
    Sense, TextureHandle, TextureOptions, Ui, Vec2,
};
use std::collections::HashMap;
use std::path::Path;

/// Extracted diff artifact from a `workspace_patch` / `workspace_write` tool step.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffArtifact {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffPreviewLine>,
    pub raw_text: String,
    /// Why the card shows less than the edit: the host capped it, or (an older host) its
    /// arguments were cut. Never filled from the tool's output (#982).
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiffPreviewLine {
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Add,
    Del,
    #[allow(dead_code)]
    Ctx,
}

/// Extracted visual/SVG/image artifact created or updated during the turn.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageArtifact {
    pub title: String,
    pub path: String,
    pub badge: String,
}

/// Extracted build/test/run console summary strip.
#[derive(Clone, Debug, PartialEq)]
pub struct ConsoleStrip {
    pub op_id: Option<String>,
    pub label: String,
    pub status_ok: bool,
    pub badge: String,
    pub is_build: bool,
}

/// Actions raised when clicking controls on inline artifacts or console strips.
#[derive(Default, Debug, PartialEq)]
pub struct ArtifactOutput {
    pub open_diff: Option<String>,
    pub open_image_popup: Option<(String, String)>,
    pub open_console: Option<Option<String>>,
    pub rebuild_and_launch: bool,
    pub copied: Option<String>,
}

/// Cached GPU textures for workspace SVG/PNG previews rendered in image artifact cards.
#[derive(Clone, Default)]
pub struct ArtifactImageCache {
    textures: HashMap<String, Option<TextureHandle>>,
}

impl std::fmt::Debug for ArtifactImageCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactImageCache")
            .field("count", &self.textures.len())
            .finish()
    }
}

impl ArtifactImageCache {
    pub fn get_or_load(
        &mut self,
        ctx: &egui::Context,
        workspace_root: Option<&Path>,
        rel_path: &str,
    ) -> Option<&TextureHandle> {
        if !self.textures.contains_key(rel_path) {
            let handle = load_artifact_texture(ctx, workspace_root, rel_path);
            self.textures.insert(rel_path.to_string(), handle);
        }
        self.textures.get(rel_path).and_then(|o| o.as_ref())
    }
}

/// Extract diff artifacts, image artifacts, and console strips from a turn's `tool_steps`.
pub fn extract_turn_extras(
    steps: &[ChatToolStep],
) -> (Vec<DiffArtifact>, Vec<ImageArtifact>, Vec<ConsoleStrip>) {
    let mut diffs = Vec::new();
    let mut images = Vec::new();
    let mut strips = Vec::new();
    let mut seen_img_paths = std::collections::HashSet::new();

    for step in steps {
        let name = step.name.as_str();
        let status_str = step.status.as_deref().unwrap_or("ok");
        let ok = status_str.eq_ignore_ascii_case("ok") || status_str.eq_ignore_ascii_case("done");

        if matches!(name, "workspace_patch" | "workspace_write") && ok {
            let edit = step_edit(step);
            let path = edit
                .as_ref()
                .map(|e| e.path.clone())
                .or_else(|| {
                    step.summary.as_deref().and_then(|s| {
                        s.split_whitespace()
                            .find(|w| w.contains('/') || w.contains('.'))
                            .map(str::to_string)
                    })
                })
                .unwrap_or_default()
                .trim()
                .to_string();

            if !path.is_empty() {
                if is_image_path(&path) {
                    if seen_img_paths.insert(path.clone()) {
                        let title = Path::new(&path)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or(&path)
                            .to_string();
                        let badge = if path.to_ascii_lowercase().ends_with(".svg") {
                            "SVG · Transparent".to_string()
                        } else {
                            Path::new(&path)
                                .extension()
                                .and_then(|e| e.to_str())
                                .unwrap_or("IMG")
                                .to_ascii_uppercase()
                        };
                        images.push(ImageArtifact { title, path, badge });
                    }
                } else {
                    // One card per edit: two patches to one file are two changes (#982).
                    diffs.push(build_diff_artifact(&path, edit.as_ref()));
                }
            }
        } else if matches!(name, "exec_build" | "exec_test" | "run_binary") {
            let is_build = name == "exec_build";
            let label = build_console_label(step);
            let dur = step
                .duration_ms
                .map(palette::format_compact_duration)
                .unwrap_or_default();
            let badge = if ok {
                if dur.is_empty() {
                    "exit=0".to_string()
                } else {
                    format!("exit=0 · {dur}")
                }
            } else if dur.is_empty() {
                format!("status={status_str}")
            } else {
                format!("{status_str} · {dur}")
            };
            strips.push(ConsoleStrip {
                op_id: step.op_id.clone(),
                label,
                status_ok: ok,
                badge,
                is_build,
            });
        }
    }

    (diffs, images, strips)
}

/// Summary diff stats `(additions, deletions)` across a turn for the Semantic Turn Rail.
pub fn turn_diff_stats(steps: &[ChatToolStep]) -> Option<(usize, usize)> {
    let (diffs, _, _) = extract_turn_extras(steps);
    if diffs.is_empty() {
        return None;
    }
    let add: usize = diffs.iter().map(|d| d.additions).sum();
    let del: usize = diffs.iter().map(|d| d.deletions).sum();
    Some((add, del))
}

/// True if any build/test console strip in the turn succeeded cleanly.
pub fn turn_has_passing_strip(steps: &[ChatToolStep]) -> bool {
    steps.iter().any(|s| {
        let st = s.status.as_deref().unwrap_or("");
        matches!(s.name.as_str(), "exec_build" | "exec_test" | "run_binary")
            && (st.eq_ignore_ascii_case("ok") || st.eq_ignore_ascii_case("done"))
    })
}

/// Render inline Diff & Image artifact cards in a responsive `1.35fr 1fr` grid (1-col below 620 pt).
pub fn render_artifacts(
    ui: &mut Ui,
    diffs: &[DiffArtifact],
    images: &[ImageArtifact],
    workspace_root: Option<&Path>,
    cache: &mut ArtifactImageCache,
) -> ArtifactOutput {
    let mut out = ArtifactOutput::default();
    if diffs.is_empty() && images.is_empty() {
        return out;
    }

    let avail = ui.available_width();
    // Pair first diff + first image side-by-side (1.35fr : 1fr) when wide enough.
    if !diffs.is_empty() && !images.is_empty() && avail >= 600.0 {
        let gap = 10.0;
        let left_w = ((avail - gap) * (1.35 / 2.35)).floor();
        let right_w = (avail - gap - left_w).max(160.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(left_w);
                    render_diff_card(ui, &diffs[0], &mut out);
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(right_w);
                    render_image_card(ui, &images[0], workspace_root, cache, &mut out);
                },
            );
        });
        for d in diffs.iter().skip(1) {
            ui.add_space(6.0);
            render_diff_card(ui, d, &mut out);
        }
        for img in images.iter().skip(1) {
            ui.add_space(6.0);
            render_image_card(ui, img, workspace_root, cache, &mut out);
        }
    } else {
        for (i, d) in diffs.iter().enumerate() {
            if i > 0 {
                ui.add_space(6.0);
            }
            render_diff_card(ui, d, &mut out);
        }
        for img in images {
            ui.add_space(6.0);
            render_image_card(ui, img, workspace_root, cache, &mut out);
        }
    }

    out
}

/// Render compact borderless Console / Build / Test strips below artifacts.
pub fn render_console_strips(ui: &mut Ui, strips: &[ConsoleStrip], out: &mut ArtifactOutput) {
    for (idx, strip) in strips.iter().enumerate() {
        if idx > 0 {
            ui.add_space(6.0);
        }
        Frame::NONE
            .fill(palette::SURFACE_1)
            .corner_radius(palette::R_CARD)
            .inner_margin(egui::Margin::symmetric(11, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let (dot_r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                    palette::paint_status_dot(
                        ui.painter(),
                        dot_r.center(),
                        3.5,
                        if strip.status_ok {
                            palette::GREEN_TEXT
                        } else {
                            palette::ROSE_TEXT
                        },
                    );
                    ui.label(
                        RichText::new(&strip.label)
                            .monospace()
                            .size(11.5)
                            .color(palette::TEXT_PRIMARY),
                    );
                    let (badge_bg, badge_fg) = if strip.status_ok {
                        (palette::GREEN_TINT, palette::GREEN_TEXT)
                    } else {
                        (palette::ROSE_TINT, palette::ROSE_TEXT)
                    };
                    Frame::NONE
                        .fill(badge_bg)
                        .corner_radius(palette::R_CHIP)
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(&strip.badge)
                                    .monospace()
                                    .size(10.5)
                                    .color(badge_fg),
                            );
                        });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if strip.is_build && strip.status_ok {
                            if palette::flat_icon_pill_button(
                                ui,
                                Some(palette::GlyphIcon::Bolt),
                                "Launch",
                                FontId::proportional(11.5),
                                palette::AMBER_TINT,
                                palette::AMBER_TINT_HI,
                                palette::AMBER_TEXT,
                                palette::AMBER_TEXT,
                                Vec2::new(9.0, 4.0),
                                CornerRadius::same(6),
                            )
                            .clicked()
                            {
                                out.rebuild_and_launch = true;
                            }
                        } else if palette::flat_pill_button(
                            ui,
                            "Console",
                            FontId::proportional(11.5),
                            palette::SURFACE_2,
                            palette::SURFACE_3,
                            palette::TEXT_SECONDARY,
                            palette::TEXT_HEADING,
                            Vec2::new(9.0, 4.0),
                            CornerRadius::same(6),
                        )
                        .clicked()
                        {
                            out.open_console = Some(strip.op_id.clone());
                        }
                    });
                });
            });
    }
}

fn render_diff_card(ui: &mut Ui, diff: &DiffArtifact, out: &mut ArtifactOutput) {
    Frame::NONE
        .fill(palette::SURFACE_1)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::same(6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Header row: file path + +add / -del stats
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(&diff.path)
                        .monospace()
                        .size(11.8)
                        .color(palette::TEXT_HEADING),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(6.0);
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if diff.deletions > 0 {
                        ui.label(
                            RichText::new(format!("-{}", diff.deletions))
                                .monospace()
                                .size(11.0)
                                .color(palette::ROSE_TEXT),
                        );
                    }
                    if diff.additions > 0 {
                        ui.label(
                            RichText::new(format!("+{}", diff.additions))
                                .monospace()
                                .size(11.0)
                                .color(palette::GREEN_TEXT),
                        );
                    }
                });
            });

            ui.add_space(6.0);

            // Recessed `#0B0D13` code well with full-bleed diff line tints (`padding: 8px 0`).
            Frame::NONE
                .fill(palette::INSET_BG)
                .corner_radius(palette::R_CTRL)
                .inner_margin(egui::Margin::symmetric(0, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for line in diff.lines.iter().take(10) {
                        let (bg, fg, prefix) = match line.kind {
                            DiffLineKind::Add => {
                                (palette::DIFF_ADD_BG, palette::DIFF_ADD_TEXT, "+ ")
                            }
                            DiffLineKind::Del => {
                                (palette::DIFF_DEL_BG, palette::DIFF_DEL_TEXT, "- ")
                            }
                            DiffLineKind::Ctx => {
                                (Color32::TRANSPARENT, palette::TEXT_SECONDARY, "  ")
                            }
                        };
                        let text = format!("{prefix}{}", line.text);
                        let row_w = ui.available_width();
                        let (r, _) = ui.allocate_exact_size(Vec2::new(row_w, 17.5), Sense::hover());
                        if ui.is_rect_visible(r) {
                            if bg != Color32::TRANSPARENT {
                                ui.painter().rect_filled(r, CornerRadius::ZERO, bg);
                            }
                            let clipped = truncate_line(&text, 88);
                            ui.painter().text(
                                Pos2::new(r.left() + 10.0, r.center().y),
                                egui::Align2::LEFT_CENTER,
                                clipped,
                                FontId::monospace(11.4),
                                fg,
                            );
                        }
                    }
                    if let Some(note) = diff.note.as_deref() {
                        ui.add_space(if diff.lines.is_empty() { 0.0 } else { 4.0 });
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            ui.label(RichText::new(note).size(11.0).color(palette::TEXT_MUTED));
                        });
                    }
                });

            ui.add_space(6.0);

            // Footer action row: `Diff View` (violet pill) on left, subtle `Copy` on right.
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                if palette::flat_pill_button(
                    ui,
                    "Diff View",
                    FontId::proportional(11.5),
                    palette::VIOLET_TINT,
                    palette::VIOLET_TINT_HI,
                    palette::VIOLET_TEXT,
                    palette::VIOLET_TEXT,
                    Vec2::new(9.0, 4.0),
                    CornerRadius::same(6),
                )
                .clicked()
                {
                    out.open_diff = Some(diff.path.clone());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(2.0);
                    if palette::subtle_icon_button(ui, None, "Copy", palette::TEXT_MUTED)
                        .on_hover_text("Copy diff preview")
                        .clicked()
                    {
                        ui.ctx().copy_text(diff.raw_text.clone());
                        out.copied = Some(format!("Copied diff · {}", diff.path));
                    }
                });
            });
        });
}

fn render_image_card(
    ui: &mut Ui,
    img: &ImageArtifact,
    workspace_root: Option<&Path>,
    cache: &mut ArtifactImageCache,
    out: &mut ArtifactOutput,
) {
    Frame::NONE
        .fill(palette::SURFACE_1)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::same(6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Header: filename + Generated tag
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(&img.title)
                        .monospace()
                        .size(11.8)
                        .color(palette::TEXT_HEADING),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(6.0);
                    Frame::NONE
                        .fill(palette::SURFACE_2)
                        .corner_radius(palette::R_CHIP)
                        .inner_margin(egui::Margin::symmetric(7, 1))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("Generated")
                                    .monospace()
                                    .size(10.5)
                                    .color(palette::TEXT_MUTED),
                            );
                        });
                });
            });

            ui.add_space(5.0);

            // Recessed `#0B0D13` image well (min-height 126 pt)
            let well_w = ui.available_width();
            let (well_rect, well_resp) =
                ui.allocate_exact_size(Vec2::new(well_w, 126.0), Sense::click());
            if well_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if well_resp.clicked() {
                out.open_image_popup = Some((img.title.clone(), img.path.clone()));
            }
            if ui.is_rect_visible(well_rect) {
                let p = ui.painter();
                p.rect_filled(well_rect, palette::R_CTRL, palette::INSET_BG);
                // Subtle violet ambient glow behind transparent SVGs
                p.circle_filled(
                    well_rect.center(),
                    42.0,
                    Color32::from_rgba_unmultiplied(0x7C, 0x4D, 0xFF, 22),
                );
                if let Some(tex) = cache.get_or_load(ui.ctx(), workspace_root, &img.path) {
                    let sz = tex.size_vec2();
                    let fit = ((well_rect.width() - 24.0) / sz.x.max(1.0))
                        .min((well_rect.height() - 24.0) / sz.y.max(1.0))
                        .min(1.0);
                    let draw_sz = sz * fit;
                    let img_rect = Rect::from_center_size(well_rect.center(), draw_sz);
                    p.image(
                        tex.id(),
                        img_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    p.text(
                        well_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        &img.title,
                        FontId::monospace(11.5),
                        palette::TEXT_MUTED,
                    );
                }

                // Bottom-right format badge
                let badge_galley = p.layout_no_wrap(
                    img.badge.clone(),
                    FontId::monospace(9.5),
                    palette::TEXT_MUTED,
                );
                let b_sz = badge_galley.size() + Vec2::new(10.0, 4.0);
                let b_rect = Rect::from_min_size(
                    Pos2::new(
                        well_rect.right() - b_sz.x - 6.0,
                        well_rect.bottom() - b_sz.y - 6.0,
                    ),
                    b_sz,
                );
                p.rect_filled(b_rect, CornerRadius::same(4), palette::SURFACE_1);
                p.galley(
                    b_rect.min + Vec2::new(5.0, 2.0),
                    badge_galley,
                    palette::TEXT_MUTED,
                );
            }

            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.add_space(2.0);
                if palette::flat_pill_button(
                    ui,
                    "Open Popup",
                    FontId::proportional(11.0),
                    palette::VIOLET_TINT,
                    palette::VIOLET_TINT_HI,
                    palette::VIOLET_TEXT,
                    palette::VIOLET_TEXT,
                    Vec2::new(9.0, 3.0),
                    palette::R_CHIP,
                )
                .clicked()
                {
                    out.open_image_popup = Some((img.title.clone(), img.path.clone()));
                }
            });
        });
}

fn is_image_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".svg")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
}

/// The edit a `workspace_patch` / `workspace_write` step made, as far as it is known.
#[derive(Clone, Debug, Default, PartialEq)]
struct StepEdit {
    path: String,
    old: Option<String>,
    new: Option<String>,
    note: Option<String>,
}

/// The step's edit: the host's structured `edit` first; else its arguments, when their
/// preview parses whole; else only the path from the cut preview. Never the output.
fn step_edit(step: &ChatToolStep) -> Option<StepEdit> {
    let text =
        |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    if let Some(e) = step.edit.as_ref() {
        let path = text(e, "path").filter(|p| !p.trim().is_empty())?;
        let truncated = e
            .get("truncated")
            .and_then(|t| t.as_bool())
            .unwrap_or(false);
        return Some(StepEdit {
            path,
            old: text(e, "old").filter(|s| !s.is_empty()),
            new: text(e, "new"),
            note: truncated
                .then(|| "Long edit: the card shows its start. Diff View has all of it.".into()),
        });
    }
    let raw = step.args_preview.as_deref()?;
    if let Ok(args) = serde_json::from_str::<serde_json::Value>(raw) {
        let path = text(&args, "path").filter(|p| !p.trim().is_empty())?;
        return Some(StepEdit {
            path,
            old: text(&args, "old_string"),
            new: text(&args, "new_string").or_else(|| text(&args, "content")),
            note: None,
        });
    }
    let path = super::stream::extract_json_str_field(raw, "path")?;
    Some(StepEdit {
        path,
        old: None,
        new: None,
        note: Some("The edit is too long to preview here. Diff View has it.".into()),
    })
}

fn build_diff_artifact(path: &str, edit: Option<&StepEdit>) -> DiffArtifact {
    let mut lines = Vec::new();
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut raw = String::new();

    if let Some(edit) = edit {
        if let Some(old) = edit.old.as_deref() {
            for l in old.lines() {
                deletions += 1;
                if lines.len() < 12 {
                    lines.push(DiffPreviewLine {
                        kind: DiffLineKind::Del,
                        text: l.to_string(),
                    });
                }
                raw.push_str("- ");
                raw.push_str(l);
                raw.push('\n');
            }
        }
        if let Some(new_s) = edit.new.as_deref() {
            for l in new_s.lines() {
                additions += 1;
                if lines.len() < 12 {
                    lines.push(DiffPreviewLine {
                        kind: DiffLineKind::Add,
                        text: l.to_string(),
                    });
                }
                raw.push_str("+ ");
                raw.push_str(l);
                raw.push('\n');
            }
        }
    }

    DiffArtifact {
        path: path.to_string(),
        additions,
        deletions,
        lines,
        raw_text: raw,
        note: match edit {
            Some(e) => e.note.clone(),
            None => Some("The edit is not available here. Diff View has it.".into()),
        },
    }
}

fn build_console_label(step: &ChatToolStep) -> String {
    if let Some(args_s) = step.args_preview.as_deref() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(args_s) {
            if let Some(pkg) = v.get("package").and_then(|p| p.as_str()) {
                return format!("{} · {pkg}", step.name);
            }
            if let Some(src) = v
                .get("source")
                .or_else(|| v.get("path"))
                .and_then(|p| p.as_str())
            {
                return format!("{} · {src}", step.name);
            }
            if let Some(kind) = v.get("kind").and_then(|p| p.as_str()) {
                return format!("{} · {kind}", step.name);
            }
        }
    }
    step.name.clone()
}

fn truncate_line(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Rasterize a workspace SVG (via `resvg`) into an egui `TextureHandle`.
pub fn load_artifact_texture(
    ctx: &egui::Context,
    workspace_root: Option<&Path>,
    rel_path: &str,
) -> Option<TextureHandle> {
    let full = if Path::new(rel_path).is_absolute() {
        Path::new(rel_path).to_path_buf()
    } else {
        workspace_root?.join(rel_path)
    };
    let bytes = std::fs::read(&full).ok()?;
    let lower = rel_path.to_ascii_lowercase();
    if lower.ends_with(".svg") {
        let opts = resvg::usvg::Options::default();
        let tree = resvg::usvg::Tree::from_data(&bytes, &opts).ok()?;
        let sz = tree.size();
        let scale = (256.0 / sz.width().max(sz.height()).max(1.0)).clamp(0.5, 4.0);
        let w = (sz.width() * scale).ceil().clamp(16.0, 512.0) as u32;
        let h = (sz.height() * scale).ceil().clamp(16.0, 512.0) as u32;
        let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
        let tf = resvg::tiny_skia::Transform::from_scale(
            w as f32 / sz.width().max(1.0),
            h as f32 / sz.height().max(1.0),
        );
        resvg::render(&tree, tf, &mut pixmap.as_mut());
        let img = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], pixmap.data());
        Some(ctx.load_texture(format!("artifact:{rel_path}"), img, TextureOptions::LINEAR))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_step(name: &str, status: &str, args: &str, ms: u64) -> ChatToolStep {
        ChatToolStep {
            id: Some("1".into()),
            op_id: Some("op-1".into()),
            round: Some(1),
            name: name.into(),
            status: Some(status.into()),
            duration_ms: Some(ms),
            args_preview: Some(args.into()),
            output_preview: None,
            class: None,
            summary: None,
            links: vec![],
            edit: None,
            output_ref: None,
        }
    }

    /// #982 M3: a long patch's arguments preview is cut, so the card takes the host's
    /// structured edit; it never shows the tool's output as if it were the change.
    #[test]
    fn diff_cards_use_the_structured_edit_never_the_output() {
        let mut cut = mk_step(
            "workspace_patch",
            "ok",
            r#"{"path":"src/a.c","old_string":"int x = 1;\nint y"#,
            5,
        );
        cut.output_preview = Some(r#"{"ok":true,"bytes_written":120,"path":"src/a.c"}"#.into());
        let (diffs, _, _) = extract_turn_extras(std::slice::from_ref(&cut));
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, "src/a.c");
        assert!(
            diffs[0]
                .lines
                .iter()
                .all(|l| !l.text.contains("bytes_written")),
            "the output is not the change: {:?}",
            diffs[0].lines
        );
        assert!(
            diffs[0].note.is_some(),
            "the card says the edit is not shown"
        );

        let mut whole = cut.clone();
        whole.edit = Some(serde_json::json!({
            "path": "src/a.c", "old": "int x = 1;", "new": "int x = 2;\nint z = 3;",
            "write": false, "replace_all": false, "truncated": true
        }));
        let (diffs, _, _) = extract_turn_extras(&[whole.clone(), whole]);
        assert_eq!(diffs.len(), 2, "two edits to one file are two cards");
        assert_eq!((diffs[0].additions, diffs[0].deletions), (2, 1));
        assert_eq!(diffs[0].lines[0].text, "int x = 1;");
        assert!(diffs[0]
            .note
            .as_deref()
            .is_some_and(|n| n.contains("Long edit")));
    }

    #[test]
    fn extracts_diff_image_and_console_strips() {
        let steps = vec![
            mk_step(
                "workspace_patch",
                "ok",
                r#"{"path":"crates/ui/src/chat/stream.rs","old_string":"a\nb","new_string":"a\nc\nd"}"#,
                42,
            ),
            mk_step(
                "workspace_write",
                "ok",
                r#"{"path":"crates/ui/assets/petard-flame.svg","content":"<svg/>"}"#,
                18,
            ),
            mk_step("exec_build", "ok", r#"{"package":"petard-ui"}"#, 1420),
        ];

        let (diffs, images, strips) = extract_turn_extras(&steps);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, "crates/ui/src/chat/stream.rs");
        assert_eq!(diffs[0].additions, 3);
        assert_eq!(diffs[0].deletions, 2);

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].title, "petard-flame.svg");
        assert_eq!(images[0].badge, "SVG · Transparent");

        assert_eq!(strips.len(), 1);
        assert_eq!(strips[0].label, "exec_build · petard-ui");
        assert!(strips[0].status_ok);
        assert!(strips[0].is_build);
        assert!(strips[0].badge.contains("exit=0"));
    }
}
