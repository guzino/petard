// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Borderless Flat Obsidian-Neon chat popups and floating text-selection popover:
//! - `ThinkingTrace`: full multi-round thought trace modal
//! - `ImagePreview`: SVG/image lightbox with zoom & glow toggle
//! - `FileViewer`: workspace file viewer with line highlight and `⌖ Attach selection to Chat`
//! - `SelectionPopover`: floating `↩ Reply` + `Copy` popover above selected chat text.

use super::artifacts::ArtifactImageCache;
use super::chips::ContextChip;
use super::client::ThinkingSegment;
use super::palette;
use super::timeline;
use eframe::egui::{
    self, Align, Align2, Area, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Key, Layout,
    Modifiers, Order, Pos2, Rect, RichText, ScrollArea, Sense, Ui, Vec2,
};
use std::path::Path;

/// Active borderless popup opened from inside the Chat surface.
#[derive(Clone, Debug)]
pub enum ChatPopup {
    ThinkingTrace {
        title: String,
        model: String,
        segments: Vec<ThinkingSegment>,
        segment_titles: Vec<String>,
        total_ms: u64,
    },
    ImagePreview {
        title: String,
        path: String,
        /// Scale over the fitted size (1 = fit); the wheel or a pinch changes it (#286).
        zoom: f32,
        /// Offset of the image center from the well center, from dragging.
        pan: Vec2,
        show_aura: bool,
    },
    FileViewer {
        path: String,
        target_line: Option<usize>,
        content: Option<String>,
        error: Option<String>,
        sel_start: Option<usize>,
        sel_end: Option<usize>,
        /// Until the first frame is drawn: start at line 1 (or the target line) instead of
        /// where the previous viewer was scrolled.
        fresh: bool,
    },
}

impl ChatPopup {
    pub fn open_file(
        workspace_root: Option<&Path>,
        path: String,
        target_line: Option<usize>,
    ) -> Self {
        let full = if Path::new(&path).is_absolute() {
            Path::new(&path).to_path_buf()
        } else if let Some(root) = workspace_root {
            root.join(&path)
        } else {
            Path::new(&path).to_path_buf()
        };
        let (content, error) = match std::fs::read_to_string(&full) {
            Ok(text) => (Some(text), None),
            Err(err) => (
                None,
                Some(format!("Could not read {}: {err}", full.display())),
            ),
        };
        let (sel_start, sel_end) = match target_line {
            Some(l) if l > 0 => (Some(l), Some(l)),
            _ => (None, None),
        };
        Self::FileViewer {
            path,
            target_line,
            content,
            error,
            sel_start,
            sel_end,
            fresh: true,
        }
    }
}

/// Actions raised by an open `ChatPopup`.
#[derive(Default)]
pub struct PopupOutput {
    pub close: bool,
    pub attach_chip: Option<ContextChip>,
    pub toast: Option<String>,
    /// A failure for the bottom bar.
    pub error: Option<String>,
}

/// Height of a popup's header row that, with the frame margin above it, drags the popup.
const POPUP_HEADER_DRAG_H: f32 = 28.0;

/// Render the active modal popup centered over the viewport with a subtle dark scrim.
pub fn show_popup(
    ctx: &egui::Context,
    popup: &mut ChatPopup,
    workspace_root: Option<&Path>,
    image_cache: &mut ArtifactImageCache,
) -> PopupOutput {
    let mut out = PopupOutput::default();
    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        out.close = true;
        return out;
    }

    let screen = ctx.screen_rect();
    // Backdrop scrim — click outside closes the modal.
    Area::new(Id::new("petard_chat_popup_scrim"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let resp = ui.allocate_response(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(screen, CornerRadius::ZERO, crate::shell::MODAL_BACKDROP);
            if resp.clicked() {
                out.close = true;
            }
        });

    let (w, max_h) = match popup {
        ChatPopup::ThinkingTrace { .. } => (
            (screen.width() * 0.62).clamp(380.0, 720.0),
            (screen.height() * 0.72).max(260.0),
        ),
        ChatPopup::ImagePreview { .. } => (
            (screen.width() * 0.56).clamp(360.0, 680.0),
            (screen.height() * 0.72).max(300.0),
        ),
        ChatPopup::FileViewer { .. } => (
            (screen.width() * 0.72).clamp(420.0, 860.0),
            (screen.height() * 0.78).max(320.0),
        ),
    };

    let body_id = Id::new("petard_chat_popup_body");
    Area::new(body_id)
        .order(Order::Tooltip)
        .anchor(
            Align2::CENTER_CENTER,
            crate::shell::popup_offset(ctx, body_id),
        )
        .show(ctx, |ui| {
            let inner = Frame::NONE
                .fill(palette::SURFACE_1)
                .corner_radius(palette::R_ISLAND)
                .inner_margin(egui::Margin::same(16))
                .show(ui, |ui| {
                    // The title band (frame edge to below the header row) drags the popup.
                    // Registered first so the header's buttons stay on top of it.
                    let band = Rect::from_min_size(
                        ui.max_rect().min - Vec2::splat(16.0),
                        Vec2::new(w + 32.0, 16.0 + POPUP_HEADER_DRAG_H),
                    );
                    crate::shell::popup_drag_handle(ui, body_id, band);
                    ui.set_width(w);
                    ui.set_max_height(max_h);
                    match popup {
                        ChatPopup::ThinkingTrace {
                            title,
                            model,
                            segments,
                            segment_titles,
                            total_ms,
                        } => show_thinking_body(
                            ui,
                            title,
                            model,
                            segments,
                            segment_titles,
                            *total_ms,
                            &mut out,
                        ),
                        ChatPopup::ImagePreview {
                            title,
                            path,
                            zoom,
                            pan,
                            show_aura,
                        } => show_image_body(
                            ui,
                            title,
                            path,
                            (zoom, pan),
                            show_aura,
                            workspace_root,
                            image_cache,
                            &mut out,
                        ),
                        ChatPopup::FileViewer {
                            path,
                            target_line,
                            content,
                            error,
                            sel_start,
                            sel_end,
                            fresh,
                        } => show_file_body(
                            ui,
                            path,
                            *target_line,
                            content.as_deref(),
                            error.as_deref(),
                            sel_start,
                            sel_end,
                            fresh,
                            workspace_root,
                            &mut out,
                        ),
                    }
                });
            let shadow = ui.ctx().layer_painter(egui::LayerId::new(
                Order::Foreground,
                Id::new("petard_chat_popup_shadow"),
            ));
            palette::paint_soft_shadow(&shadow, inner.response.rect, palette::R_ISLAND);
        });

    out
}

fn show_thinking_body(
    ui: &mut Ui,
    title: &str,
    model: &str,
    segments: &[ThinkingSegment],
    segment_titles: &[String],
    total_ms: u64,
    out: &mut PopupOutput,
) {
    ui.horizontal(|ui| {
        ui.style_mut().interaction.selectable_labels = false;
        ui.label(
            RichText::new(title)
                .size(14.0)
                .strong()
                .color(palette::VIOLET_TEXT),
        );
        if !model.is_empty() {
            Frame::NONE
                .fill(palette::SURFACE_2)
                .corner_radius(palette::R_CHIP)
                .inner_margin(egui::Margin::symmetric(7, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(model)
                            .monospace()
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    );
                });
        }
        if total_ms > 0 {
            ui.label(
                RichText::new(palette::format_compact_duration(total_ms))
                    .monospace()
                    .size(11.0)
                    .color(palette::TEXT_MUTED),
            );
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if close_pill(ui) {
                out.close = true;
            }
            if palette::flat_pill_button(
                ui,
                "Copy",
                FontId::proportional(11.5),
                palette::SURFACE_2,
                palette::SURFACE_3,
                palette::TEXT_SECONDARY,
                palette::TEXT_PRIMARY,
                Vec2::new(9.0, 4.0),
                palette::R_CTRL,
            )
            .clicked()
            {
                let combined: String = segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                ui.ctx().copy_text(combined);
                out.toast = Some("Copied thinking trace".into());
            }
        });
    });

    ui.add_space(10.0);

    ScrollArea::vertical().max_height(460.0).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        for (idx, seg) in segments.iter().enumerate() {
            Frame::NONE
                .fill(palette::INSET_BG)
                .corner_radius(palette::R_CTRL)
                .inner_margin(egui::Margin::same(11))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let seg_title = segment_titles
                            .get(idx)
                            .filter(|s| !s.trim().is_empty())
                            .cloned()
                            .unwrap_or_else(|| timeline::derive_reasoning_title(&seg.text, &[]));
                        ui.label(
                            RichText::new(seg_title)
                                .size(12.2)
                                .strong()
                                .color(palette::TEXT_HEADING),
                        );
                        let words = seg.text.split_whitespace().count();
                        if words > 0 {
                            let wlbl = if words == 1 {
                                "1 word".to_string()
                            } else {
                                format!("{words} words")
                            };
                            ui.label(RichText::new(wlbl).size(10.8).color(palette::TEXT_MUTED));
                        }
                        if let Some(ms) = seg.duration_ms.filter(|&m| m > 0) {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(palette::format_compact_duration(ms))
                                        .monospace()
                                        .size(10.8)
                                        .color(palette::TEXT_MUTED),
                                );
                            });
                        }
                    });
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&seg.text)
                                .size(12.5)
                                .color(palette::TEXT_SECONDARY),
                        )
                        .wrap()
                        .selectable(true),
                    );
                });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn show_image_body(
    ui: &mut Ui,
    title: &str,
    path: &str,
    (zoom, pan): (&mut f32, &mut Vec2),
    show_aura: &mut bool,
    workspace_root: Option<&Path>,
    cache: &mut ArtifactImageCache,
    out: &mut PopupOutput,
) {
    ui.horizontal(|ui| {
        ui.style_mut().interaction.selectable_labels = false;
        ui.label(
            RichText::new(title)
                .monospace()
                .size(13.5)
                .strong()
                .color(palette::TEXT_PRIMARY),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if close_pill(ui) {
                out.close = true;
            }
            let fitted = (*zoom - 1.0).abs() < 0.01 && *pan == Vec2::ZERO;
            if palette::flat_pill_button(
                ui,
                &if fitted {
                    "2× Zoom".to_string()
                } else {
                    format!("{:.0}% · Fit", *zoom * 100.0)
                },
                FontId::proportional(11.5),
                palette::SURFACE_2,
                palette::SURFACE_3,
                palette::TEXT_SECONDARY,
                palette::TEXT_PRIMARY,
                Vec2::new(9.0, 4.0),
                palette::R_CTRL,
            )
            .on_hover_text("Scroll to zoom at the pointer, drag to pan")
            .clicked()
            {
                (*zoom, *pan) = if fitted {
                    (2.0, Vec2::ZERO)
                } else {
                    (1.0, Vec2::ZERO)
                };
            }
            if palette::flat_pill_button(
                ui,
                if *show_aura { "Aura: On" } else { "Aura: Off" },
                FontId::proportional(11.5),
                if *show_aura {
                    palette::VIOLET_TINT
                } else {
                    palette::SURFACE_2
                },
                palette::VIOLET_TINT_HI,
                if *show_aura {
                    palette::VIOLET_TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
                palette::VIOLET_TEXT,
                Vec2::new(9.0, 4.0),
                palette::R_CTRL,
            )
            .clicked()
            {
                *show_aura = !*show_aura;
            }
        });
    });

    ui.add_space(10.0);

    let well_w = ui.available_width();
    let (rect, well) = ui.allocate_exact_size(Vec2::new(well_w, 340.0), Sense::drag());
    if well.dragged() {
        *pan += well.drag_delta();
    }
    if let Some(cursor) = well.hover_pos() {
        // Wheel or pinch over the well zooms at the pointer; the chat behind does not scroll.
        let factor = ui.input_mut(|i| {
            let f = i.zoom_delta() * (i.smooth_scroll_delta.y * 0.0015).exp();
            i.smooth_scroll_delta = Vec2::ZERO;
            f
        });
        if (factor - 1.0).abs() > f32::EPSILON {
            (*zoom, *pan) = zoom_at(*zoom, *pan, factor, cursor - rect.center());
        }
    }
    if ui.is_rect_visible(rect) {
        let p = ui.painter().with_clip_rect(rect);
        p.rect_filled(rect, palette::R_CARD, palette::INSET_BG);
        if *show_aura {
            p.circle_filled(
                rect.center(),
                105.0,
                Color32::from_rgba_unmultiplied(0x7C, 0x4D, 0xFF, 28),
            );
        }
        if let Some(tex) = cache.get_or_load(ui.ctx(), workspace_root, path) {
            let sz = tex.size_vec2();
            let base_fit = ((rect.width() - 40.0) / sz.x.max(1.0))
                .min((rect.height() - 40.0) / sz.y.max(1.0))
                .min(1.5);
            let draw_sz = sz * base_fit * *zoom;
            let img_rect = Rect::from_center_size(rect.center() + *pan, draw_sz);
            p.image(
                tex.id(),
                img_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            p.text(
                rect.center(),
                Align2::CENTER_CENTER,
                format!("Preview unavailable for {path}"),
                FontId::monospace(12.0),
                palette::TEXT_MUTED,
            );
        }
    }

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let local = local_file_path(workspace_root, path).filter(|p| p.is_file());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let open = palette::flat_pill_button(
                ui,
                "Open externally",
                FontId::proportional(11.5),
                palette::SURFACE_2,
                palette::SURFACE_3,
                if local.is_some() {
                    palette::TEXT_SECONDARY
                } else {
                    palette::TEXT_MUTED
                },
                palette::TEXT_PRIMARY,
                Vec2::new(9.0, 4.0),
                palette::R_CTRL,
            );
            let open = match &local {
                Some(_) => open.on_hover_text("Open in the default image viewer"),
                None => open.on_hover_text("The file is not on this machine"),
            };
            if open.clicked() {
                if let Some(file) = &local {
                    if let Err(e) = open_with_default_app(file) {
                        out.error = Some(format!("Could not open {path}: {e}"));
                    }
                }
            }
            if palette::flat_pill_button(
                ui,
                "Copy path",
                FontId::proportional(11.5),
                palette::SURFACE_2,
                palette::SURFACE_3,
                palette::TEXT_SECONDARY,
                palette::TEXT_PRIMARY,
                Vec2::new(9.0, 4.0),
                palette::R_CTRL,
            )
            .clicked()
            {
                ui.ctx().copy_text(path.to_string());
                out.toast = Some("Path copied".into());
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(path)
                            .monospace()
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    )
                    .truncate(),
                )
                .on_hover_text(path);
            });
        });
    });
}

/// Zoom by `factor` keeping the image point under `cursor` (relative to the well center)
/// in place. The zoom stays within 0.25×..8× of the fitted size.
fn zoom_at(zoom: f32, pan: Vec2, factor: f32, cursor: Vec2) -> (f32, Vec2) {
    let new_zoom = (zoom * factor).clamp(0.25, 8.0);
    let k = new_zoom / zoom;
    (new_zoom, cursor - (cursor - pan) * k)
}

/// The previewed file on this machine: absolute, or under the local project folder.
fn local_file_path(workspace_root: Option<&Path>, path: &str) -> Option<std::path::PathBuf> {
    let p = Path::new(path);
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace_root?.join(p)
    };
    // Rebuild from components: on Windows this turns the `/` in agent-written paths into
    // `\`, which explorer needs (a mixed `C:\proj\out/plot.png` opens a default folder).
    Some(full.components().collect())
}

/// File types "Open externally" hands to the desktop: images, documents, text, data and
/// source that default apps only show. Paths come from agent output, so this is an
/// allow-list: anything else (programs, scripts, shortcuts, consoles, help files) could run.
const VIEWABLE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "webp", "svg", "ico", "tif", "tiff", "pdf", "txt", "md",
    "log", "csv", "tsv", "json", "jsonl", "yaml", "yml", "toml", "ini", "cfg", "conf", "xml",
    "diff", "patch", "rs", "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "go", "java", "kt", "s",
    "asm", "ld", "cmake", "mk",
];

/// Whether the desktop would only show `file`. Names Windows would rewrite (a trailing dot or
/// space turns `evil.bat.` into `evil.bat`) or that address a stream (`a.txt:x`) are refused.
fn is_viewable(file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.ends_with('.') || name.ends_with(' ') || name.contains(':') {
        return false;
    }
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIEWABLE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Open a local file with the desktop's default application.
fn open_with_default_app(file: &Path) -> std::io::Result<()> {
    if !is_viewable(file) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "not opened: only images, documents, text and source open externally",
        ));
    }
    // A folder named like a file (`shots.png`) would open in Explorer instead.
    if !file.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not opened: not a file",
        ));
    }
    // explorer splits its argument at commas (`evil.bat,.png`); refuse rather than guess.
    if cfg!(windows) && file.to_string_lossy().contains(',') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not opened: paths with a comma cannot be passed to explorer safely",
        ));
    }
    #[cfg(windows)]
    let mut cmd = {
        // `explorer <file>` opens it with its associated app, with no console window.
        let mut c = std::process::Command::new("explorer");
        c.arg(file);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(file);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(file);
        c
    };
    spawn_detached(cmd)
}

/// Starts `cmd` and reaps it on a helper thread, so no zombie is left behind.
fn spawn_detached(mut cmd: std::process::Command) -> std::io::Result<()> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn show_file_body(
    ui: &mut Ui,
    path: &str,
    target_line: Option<usize>,
    content: Option<&str>,
    error: Option<&str>,
    sel_start: &mut Option<usize>,
    sel_end: &mut Option<usize>,
    fresh: &mut bool,
    workspace_root: Option<&Path>,
    out: &mut PopupOutput,
) {
    let line_count = content.map_or(0, |t| t.lines().count().min(FILE_VIEW_MAX_LINES));
    // Keyboard (#285): Up / Down move the selected line, Shift extends it, Ctrl+C copies it.
    let mut stepped = false;
    // The viewer owns the keyboard: a text box focused behind it (the composer) would
    // otherwise also take these arrows and Ctrl+C. Only when it opens, so a dialog opened
    // over the viewer later (Settings) keeps its own text focus. Only once there are lines
    // to own: `fresh` clears on the first frame that shows content, so an errored or still
    // loading viewer must not take focus every frame.
    if *fresh && content.is_some() && crate::shortcuts::text_input_focused(ui.ctx()) {
        ui.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
    }
    if line_count > 0 {
        let (shift_up, shift_down, up, down) = ui.input_mut(take_line_arrows);
        for (go, delta, extend) in [
            (up, -1, false),
            (down, 1, false),
            (shift_up, -1, true),
            (shift_down, 1, true),
        ] {
            if go {
                (*sel_start, *sel_end) =
                    step_selection(*sel_start, *sel_end, delta, extend, line_count, target_line);
                stepped = true;
            }
        }
    }
    if let (Some(text), Some((lo, hi))) = (content, selection_range(*sel_start, *sel_end)) {
        let copy = ui.input_mut(|i| {
            let n = i.events.len();
            i.events.retain(|e| !matches!(e, egui::Event::Copy));
            i.events.len() != n
        });
        if copy {
            ui.ctx().copy_text(selected_excerpt(text, lo, hi));
            out.toast = Some(format!("Copied lines {lo}–{hi}"));
        }
    }
    ui.horizontal(|ui| {
        ui.style_mut().interaction.selectable_labels = false;
        ui.label(
            RichText::new(path)
                .monospace()
                .size(13.0)
                .strong()
                .color(palette::TEAL_TEXT),
        );
        if let Some(line) = target_line {
            Frame::NONE
                .fill(palette::SURFACE_2)
                .corner_radius(palette::R_CHIP)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(":{line}"))
                            .monospace()
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    );
                });
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if close_pill(ui) {
                out.close = true;
            }
            if let (Some(text), Some(s)) = (content, *sel_start) {
                let e = sel_end.unwrap_or(s);
                let (lo, hi) = if s <= e { (s, e) } else { (e, s) };
                let label = format!("Attach :{lo}–{hi} to Chat");
                if palette::flat_icon_pill_button(
                    ui,
                    Some(palette::GlyphIcon::Target),
                    &label,
                    FontId::proportional(11.5),
                    palette::VIOLET_TINT,
                    palette::VIOLET_TINT_HI,
                    palette::VIOLET_TEXT,
                    palette::VIOLET_TEXT,
                    Vec2::new(9.0, 4.0),
                    palette::R_CTRL,
                )
                .clicked()
                {
                    let excerpt = selected_excerpt(text, lo, hi);
                    out.attach_chip = Some(ContextChip::from_selection(path, lo, hi, excerpt));
                    out.toast = Some(format!("Attached {path} :{lo}–{hi}"));
                    out.close = true;
                }
            }
        });
    });

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(
                "Click a line (Shift+click or Shift+arrows for a range) to attach it to Chat; \
                 Ctrl+C copies it.",
            )
            .size(11.0)
            .color(palette::TEXT_MUTED),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            file_actions(
                ui,
                path,
                target_line,
                (*sel_start, *sel_end),
                workspace_root,
                out,
            );
        });
    });
    ui.add_space(6.0);

    if let Some(err) = error {
        Frame::NONE
            .fill(palette::ROSE_TINT)
            .corner_radius(palette::R_CTRL)
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.label(RichText::new(err).size(12.0).color(palette::ROSE_TEXT));
            });
        return;
    }

    let Some(text) = content else {
        return;
    };

    let (lo, hi) = match (*sel_start, *sel_end) {
        (Some(a), Some(b)) => (a.min(b), a.max(b)),
        (Some(a), None) => (a, a),
        _ => (0, 0),
    };
    let shift_held = ui.input(|i| i.modifiers.shift);

    Frame::NONE
        .fill(palette::INSET_BG)
        .corner_radius(palette::R_CTRL)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            // Long lines scroll horizontally inside the inset well instead of painting past the
            // card; the line-number gutter stays pinned while the code scrolls under it.
            let code_font = FontId::monospace(11.5);
            let lines: Vec<String> = text
                .lines()
                .take(FILE_VIEW_MAX_LINES)
                .map(|l| l.replace('\t', "    "))
                .collect();
            let char_w = ui.fonts(|f| f.glyph_width(&code_font, 'M')).max(1.0);
            let widest = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) as f32;
            let content_w = FILE_GUTTER_W + widest * char_w + 16.0;
            // Solid (non-floating) bars reserve their own lanes, and the viewport gets a fixed
            // height, so the code clip is exactly the visible box: nothing paints under the bars
            // or leaks into the well padding left of the gutter.
            let scroll_style = egui::style::ScrollStyle::solid();
            let bar_lane = scroll_style.allocated_width();
            ui.spacing_mut().scroll = scroll_style;
            let needs_h_bar = content_w > ui.available_width();
            let view_h = (lines.len() as f32 * 17.0 + if needs_h_bar { bar_lane } else { 0.0 })
                .clamp(17.0, 460.0);
            let view =
                Rect::from_min_size(ui.cursor().min, Vec2::new(ui.available_width(), view_h));
            let needs_v_bar = lines.len() as f32 * 17.0 > view_h;
            let code_clip = Rect::from_min_max(
                view.min,
                Pos2::new(
                    view.right() - if needs_v_bar { bar_lane } else { 0.0 },
                    view.bottom() - if needs_h_bar { bar_lane } else { 0.0 },
                ),
            )
            .intersect(ui.clip_rect());
            let first_frame = std::mem::take(fresh);
            let mut area = ScrollArea::both()
                .max_height(view_h)
                .min_scrolled_height(view_h)
                .auto_shrink([false, false]);
            if first_frame {
                // The scroll state outlives the popup; a newly opened file starts at the top.
                area = area.scroll_offset(Vec2::ZERO);
            }
            let area_out = area.show_viewport(ui, |ui, viewport| {
                ui.set_clip_rect(code_clip);
                ui.spacing_mut().item_spacing.y = 0.0;
                let row_w = ui.available_width().max(content_w);
                for (idx, line) in lines.iter().enumerate() {
                    let ln = idx + 1;
                    let selected = lo > 0 && ln >= lo && ln <= hi;
                    let is_target = target_line == Some(ln);
                    let (r, resp) = ui.allocate_exact_size(Vec2::new(row_w, 17.0), Sense::click());
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if resp.clicked() {
                        if shift_held && sel_start.is_some() {
                            *sel_end = Some(ln);
                        } else {
                            *sel_start = Some(ln);
                            *sel_end = Some(ln);
                        }
                    }
                    if is_target && first_frame {
                        ui.scroll_to_rect(r, Some(Align::Center));
                    }
                    if stepped && *sel_end == Some(ln) {
                        ui.scroll_to_rect(r, None);
                    }
                    if !ui.is_rect_visible(r) {
                        continue;
                    }
                    let bg = if selected {
                        palette::VIOLET_TINT
                    } else if is_target {
                        Color32::from_rgba_unmultiplied(0x5E, 0xEA, 0xD4, 22)
                    } else if resp.hovered() {
                        palette::SURFACE_1
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(r, CornerRadius::same(3), bg);
                    }
                    ui.painter().text(
                        Pos2::new(r.left() + FILE_GUTTER_W, r.center().y),
                        Align2::LEFT_CENTER,
                        line,
                        code_font.clone(),
                        palette::CODE_TEXT,
                    );
                    // Pinned gutter: opaque strip at the visible left edge, then the number.
                    let gutter_left = r.left() + viewport.min.x;
                    let gutter = Rect::from_min_max(
                        Pos2::new(gutter_left, r.top()),
                        Pos2::new(gutter_left + FILE_GUTTER_W - 6.0, r.bottom()),
                    );
                    ui.painter()
                        .rect_filled(gutter, CornerRadius::ZERO, palette::INSET_BG);
                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(gutter, CornerRadius::same(3), bg);
                    }
                    ui.painter().text(
                        Pos2::new(gutter_left + 34.0, r.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{ln}"),
                        FontId::monospace(10.5),
                        if selected {
                            palette::VIOLET_TEXT
                        } else {
                            palette::TEXT_MUTED
                        },
                    );
                }
            });
            crate::shell::middle_autoscroll(ui, &area_out);
        });
}

/// Copy path, Copy path:line, Open externally and Show in folder for the viewed file.
fn file_actions(
    ui: &mut Ui,
    path: &str,
    target_line: Option<usize>,
    (sel_start, sel_end): (Option<usize>, Option<usize>),
    workspace_root: Option<&Path>,
    out: &mut PopupOutput,
) {
    let pill = |ui: &mut Ui, label: &str, enabled: bool| {
        palette::flat_pill_button(
            ui,
            label,
            FontId::proportional(11.0),
            palette::SURFACE_2,
            palette::SURFACE_3,
            if enabled {
                palette::TEXT_SECONDARY
            } else {
                palette::TEXT_MUTED
            },
            palette::TEXT_PRIMARY,
            Vec2::new(8.0, 3.0),
            palette::R_CTRL,
        )
    };
    let local = local_file_path(workspace_root, path).filter(|p| p.is_file());
    let not_here = "The file is not on this machine";
    let folder = pill(ui, "Show in folder", local.is_some());
    let folder = match &local {
        Some(_) => folder,
        None => folder.on_hover_text(not_here),
    };
    if folder.clicked() {
        if let Some(file) = &local {
            if let Err(e) = show_in_folder(file) {
                out.error = Some(format!("Could not show {path}: {e}"));
            }
        }
    }
    let open = pill(ui, "Open externally", local.is_some());
    let open = match &local {
        Some(_) => open.on_hover_text("Open with the default application"),
        None => open.on_hover_text(not_here),
    };
    if open.clicked() {
        if let Some(file) = &local {
            if let Err(e) = open_with_default_app(file) {
                out.error = Some(format!("Could not open {path}: {e}"));
            }
        }
    }
    if let Some(at) = path_with_lines(path, selection_range(sel_start, sel_end), target_line) {
        if pill(ui, "Copy path:line", true).clicked() {
            ui.ctx().copy_text(at.clone());
            out.toast = Some(format!("Copied {at}"));
        }
    }
    if pill(ui, "Copy path", true).clicked() {
        ui.ctx().copy_text(path.to_string());
        out.toast = Some("Path copied".into());
    }
}

/// The selected line range, low to high.
fn selection_range(start: Option<usize>, end: Option<usize>) -> Option<(usize, usize)> {
    let s = start?;
    let e = end.unwrap_or(s);
    Some((s.min(e), s.max(e)))
}

/// Lines `lo..=hi` (1-based) of `text`.
fn selected_excerpt(text: &str, lo: usize, hi: usize) -> String {
    // A target line past the end of the file selects nothing real: copy the last line.
    let count = text.lines().count().max(1);
    let (lo, hi) = (lo.min(count), hi.min(count));
    text.lines()
        .skip(lo.saturating_sub(1))
        .take(hi + 1 - lo.max(1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `path:lo` or `path:lo-hi` for the selection, else `path:target`; `None` with neither.
fn path_with_lines(
    path: &str,
    selection: Option<(usize, usize)>,
    target_line: Option<usize>,
) -> Option<String> {
    match (selection, target_line) {
        (Some((lo, hi)), _) if lo == hi => Some(format!("{path}:{lo}")),
        (Some((lo, hi)), _) => Some(format!("{path}:{lo}-{hi}")),
        (None, Some(t)) => Some(format!("{path}:{t}")),
        (None, None) => None,
    }
}

/// Up / Down (`delta` -1 / 1) on the line selection: moves a single selected line, or with
/// `extend` moves only the end. With nothing selected it starts at the target line or 1.
fn step_selection(
    start: Option<usize>,
    end: Option<usize>,
    delta: isize,
    extend: bool,
    lines: usize,
    target_line: Option<usize>,
) -> (Option<usize>, Option<usize>) {
    let clamp = |n: isize| n.clamp(1, lines.max(1) as isize) as usize;
    let Some(s) = start else {
        let at = clamp(target_line.unwrap_or(1) as isize);
        return (Some(at), Some(at));
    };
    let next = clamp(end.unwrap_or(s) as isize + delta);
    if extend {
        (Some(s), Some(next))
    } else {
        (Some(next), Some(next))
    }
}

/// Reveal a local file in the system file manager (selected on Windows).
/// File-viewer arrows as `(shift_up, shift_down, up, down)`. Shift is taken first:
/// `consume_key(NONE, ..)` also matches a Shift+arrow press.
fn take_line_arrows(i: &mut egui::InputState) -> (bool, bool, bool, bool) {
    (
        i.consume_key(Modifiers::SHIFT, Key::ArrowUp),
        i.consume_key(Modifiers::SHIFT, Key::ArrowDown),
        i.consume_key(Modifiers::NONE, Key::ArrowUp),
        i.consume_key(Modifiers::NONE, Key::ArrowDown),
    )
}

/// Shows a project file in the system file manager, for callers outside the viewer (the
/// Review Change Story menu). Refuses a path that is not a file on this machine.
pub(crate) fn reveal_project_file(workspace_root: Option<&Path>, path: &str) -> Result<(), String> {
    let file = local_file_path(workspace_root, path)
        .filter(|p| p.is_file())
        .ok_or_else(|| format!("{path} is not on this machine"))?;
    show_in_folder(&file).map_err(|e| format!("Could not show {path}: {e}"))
}

/// explorer's `/select,"path"` argument.
#[cfg_attr(not(windows), allow(dead_code))]
fn select_arg(file: &Path) -> String {
    format!("/select,\"{}\"", file.display())
}

pub(crate) fn show_in_folder(file: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // explorer parses `/select,"path"` itself and rejects Rust's quoting of the whole
        // argument, so pass it raw; the path is already native (see `local_file_path`).
        std::process::Command::new("explorer")
            .raw_arg(select_arg(file))
            .spawn()
            .map(|_| ())
    }
    // `open -R` reveals in Finder without opening anything: opening the parent folder
    // would launch it when it is a bundle (`Report.app/notes.txt`).
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        cmd.arg("-R").arg(file);
        spawn_detached(cmd)
    }
    // The parent folder in the file manager; a directory is never executed by xdg-open.
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(file.parent().unwrap_or(file));
        spawn_detached(cmd)
    }
}

/// Line-number gutter width (numbers right-aligned at 34, code starts at 44).
const FILE_GUTTER_W: f32 = 44.0;
const FILE_VIEW_MAX_LINES: usize = 2000;

fn close_pill(ui: &mut Ui) -> bool {
    palette::flat_icon_pill_button(
        ui,
        Some(palette::GlyphIcon::Close),
        "",
        FontId::proportional(11.5),
        palette::SURFACE_2,
        palette::SURFACE_3,
        palette::TEXT_SECONDARY,
        palette::TEXT_HEADING,
        Vec2::new(7.0, 4.0),
        palette::R_CTRL,
    )
    .on_hover_text("Close (Esc)")
    .clicked()
}

// ── Floating Text-Selection Popover ───────────────────────────────────────────

/// Tracks an active text selection inside the chat timeline to show a floating
/// `↩ Reply` / `Copy` popover (`SURFACE_3`, `r=8`).
#[derive(Debug, Clone, Default)]
pub struct SelectionPopoverState {
    pub active: Option<ActiveTextSelection>,
    pub last_rect: Option<Rect>,
}

impl SelectionPopoverState {
    pub fn dismiss(&mut self) {
        self.active = None;
        self.last_rect = None;
    }
}

#[derive(Clone, Debug)]
pub struct ActiveTextSelection {
    pub msg_id: String,
    pub author: String,
    pub snippet: String,
    pub anchor: Pos2,
}

#[derive(Default)]
pub struct SelectionPopoverOutput {
    pub reply_quote: Option<(String, String, String)>,
    pub copied: bool,
}

/// Show the floating selection popover if text is selected inside the chat stream.
pub fn show_selection_popover(
    ctx: &egui::Context,
    state: &mut SelectionPopoverState,
) -> SelectionPopoverOutput {
    let mut out = SelectionPopoverOutput::default();
    if ctx.input(|i| {
        i.key_pressed(Key::Escape)
            || i.raw_scroll_delta.length_sq() > 0.01
            || i.smooth_scroll_delta.length_sq() > 0.01
    }) {
        state.dismiss();
        return out;
    }

    // Dismiss when the user starts clicking/dragging anywhere outside the popover itself.
    if let Some(prev_rect) = state.last_rect {
        let clicked_outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| !prev_rect.contains(p))
        });
        if clicked_outside {
            state.dismiss();
            return out;
        }
    }

    // Also inspect egui's built-in selectable-label selection state if nothing explicit is active.
    let has_label_sel = egui::text_selection::LabelSelectionState::load(ctx).has_selection();
    if !has_label_sel {
        state.dismiss();
        return out;
    }

    let Some(sel) = state.active.clone() else {
        state.last_rect = None;
        return out;
    };

    let screen = ctx.screen_rect();
    let pos = Pos2::new(
        (sel.anchor.x - 68.0).clamp(screen.left() + 8.0, (screen.right() - 160.0).max(8.0)),
        (sel.anchor.y - 38.0).clamp(screen.top() + 8.0, (screen.bottom() - 44.0).max(8.0)),
    );

    let area_resp = Area::new(Id::new("petard_chat_sel_popover"))
        .order(Order::Tooltip)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            let inner = Frame::NONE
                .fill(palette::SURFACE_3)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if palette::flat_icon_pill_button(
                            ui,
                            Some(palette::GlyphIcon::Reply),
                            "Reply",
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
                            out.reply_quote =
                                Some((sel.author.clone(), sel.snippet.clone(), sel.msg_id.clone()));
                            state.dismiss();
                        }
                        if palette::flat_pill_button(
                            ui,
                            "Copy",
                            FontId::proportional(11.5),
                            palette::SURFACE_2,
                            palette::BTN_HOVER,
                            palette::TEXT_SECONDARY,
                            palette::TEXT_HEADING,
                            Vec2::new(9.0, 4.0),
                            CornerRadius::same(6),
                        )
                        .clicked()
                        {
                            ui.ctx().copy_text(sel.snippet.clone());
                            out.copied = true;
                            state.dismiss();
                        }
                    });
                });
            let shadow = ui.ctx().layer_painter(egui::LayerId::new(
                Order::Foreground,
                Id::new("petard_chat_sel_popover_shadow"),
            ));
            palette::paint_soft_shadow(&shadow, inner.response.rect, CornerRadius::same(8));
            inner.response.rect
        });
    if state.active.is_some() {
        state.last_rect = Some(area_resp.inner);
    }

    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn shift_arrows_are_read_as_extend_not_move() {
        let ctx = egui::Context::default();
        let press = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let mut got = None;
        let _ = ctx.run(
            egui::RawInput {
                events: vec![
                    press(egui::Key::ArrowDown, egui::Modifiers::SHIFT),
                    press(egui::Key::ArrowUp, egui::Modifiers::NONE),
                ],
                ..Default::default()
            },
            |ctx| got = Some(ctx.input_mut(super::take_line_arrows)),
        );
        assert_eq!(got, Some((false, true, true, false)));
    }

    #[test]
    fn keyboard_line_selection_moves_and_extends() {
        use super::step_selection as step;
        // Nothing selected: start at the target line, else line 1.
        assert_eq!(step(None, None, 1, false, 50, Some(7)), (Some(7), Some(7)));
        assert_eq!(step(None, None, -1, false, 50, None), (Some(1), Some(1)));
        // Move a single line, clamped to the file.
        assert_eq!(
            step(Some(7), Some(7), 1, false, 50, None),
            (Some(8), Some(8))
        );
        assert_eq!(
            step(Some(1), Some(1), -1, false, 50, None),
            (Some(1), Some(1))
        );
        assert_eq!(
            step(Some(50), Some(50), 1, false, 50, None),
            (Some(50), Some(50))
        );
        // Shift extends the end only, in either direction.
        assert_eq!(
            step(Some(7), Some(9), 1, true, 50, None),
            (Some(7), Some(10))
        );
        assert_eq!(
            step(Some(7), Some(7), -1, true, 50, None),
            (Some(7), Some(6))
        );
        // Plain arrows from a range collapse to one line past its end.
        assert_eq!(
            step(Some(7), Some(9), 1, false, 50, None),
            (Some(10), Some(10))
        );
    }

    #[test]
    fn copy_text_and_path_with_lines() {
        let text = "one\ntwo\nthree\nfour";
        assert_eq!(super::selected_excerpt(text, 2, 3), "two\nthree");
        assert_eq!(super::selected_excerpt(text, 4, 4), "four");
        assert_eq!(
            super::selected_excerpt(text, 40, 40),
            "four",
            "past EOF clamps"
        );
        assert_eq!(super::selection_range(Some(5), Some(2)), Some((2, 5)));
        assert_eq!(super::selection_range(Some(5), None), Some((5, 5)));
        let p = |sel, t| super::path_with_lines("src/a.rs", sel, t);
        assert_eq!(p(Some((4, 4)), None).as_deref(), Some("src/a.rs:4"));
        assert_eq!(p(Some((4, 9)), Some(1)).as_deref(), Some("src/a.rs:4-9"));
        assert_eq!(p(None, Some(12)).as_deref(), Some("src/a.rs:12"));
        assert_eq!(p(None, None), None);
    }

    #[test]
    fn wheel_zoom_keeps_the_point_under_the_pointer() {
        use eframe::egui::Vec2;
        let (zoom, pan) = (1.0, Vec2::new(10.0, -5.0));
        let cursor = Vec2::new(80.0, 40.0);
        // The image point under the cursor, in fitted-image units.
        let under = |zoom: f32, pan: Vec2| (cursor - pan) / zoom;
        let (z2, p2) = super::zoom_at(zoom, pan, 1.5, cursor);
        assert!((z2 - 1.5).abs() < 1e-6);
        assert!((under(z2, p2) - under(zoom, pan)).length() < 1e-4);
        // Clamped, and the point still holds at the clamp.
        let (z3, p3) = super::zoom_at(7.0, pan, 4.0, cursor);
        assert_eq!(z3, 8.0);
        assert!((under(z3, p3) - under(7.0, pan)).length() < 1e-4);
        let (z4, _) = super::zoom_at(0.3, pan, 0.1, cursor);
        assert_eq!(z4, 0.25);
    }

    #[test]
    fn local_file_path_resolves_against_the_project_folder() {
        let root = std::path::Path::new("/work/proj");
        assert_eq!(
            super::local_file_path(Some(root), "out/plot.svg"),
            Some(root.join("out/plot.svg"))
        );
        assert_eq!(super::local_file_path(None, "out/plot.svg"), None);
    }

    #[test]
    fn opened_paths_use_native_separators_and_refuse_programs() {
        let root = std::env::temp_dir();
        let p = super::local_file_path(Some(&root), "out/plot.png").unwrap();
        assert_eq!(
            super::select_arg(std::path::Path::new("my dir/a b.png")),
            "/select,\"my dir/a b.png\""
        );
        assert_eq!(p, root.join("out").join("plot.png"));
        #[cfg(windows)]
        assert!(!p.to_string_lossy().contains('/'), "{p:?}");
        for f in [
            "build.bat",
            "x.EXE",
            "run.lnk",
            "a.vbs",
            "s.js",
            "setup.sh",
            "evil.bat.",
            "evil.bat ",
            "a.msc",
            "h.chm",
            "x.scf",
            "s.settingcontent-ms",
            "p.py",
            "w.pyw",
            "note.txt:evil.exe",
            "Makefile",
            "page.html",
            "some/dir",
        ] {
            assert!(!super::is_viewable(std::path::Path::new(f)), "{f}");
            assert!(super::open_with_default_app(std::path::Path::new(f)).is_err());
        }
        #[cfg(windows)]
        assert!(super::open_with_default_app(std::path::Path::new("evil.bat,.png")).is_err());
        // A folder with a viewable name is not opened (it would open in Explorer).
        let dir = std::env::temp_dir().join(format!("petard-dir-{}.png", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let opened = super::open_with_default_app(&dir);
        let _ = std::fs::remove_dir(&dir);
        assert!(opened.is_err(), "a directory opened externally");
        for f in [
            "plot.png",
            "notes.TXT",
            "src/main.rs",
            "trace.json",
            "a b/c.pdf",
        ] {
            assert!(super::is_viewable(std::path::Path::new(f)), "{f}");
        }
    }

    use super::*;

    fn sample_selection() -> SelectionPopoverState {
        SelectionPopoverState {
            active: Some(ActiveTextSelection {
                msg_id: "m1".into(),
                author: "Petard".into(),
                snippet: "Selected response text".into(),
                anchor: Pos2::new(240.0, 200.0),
            }),
            last_rect: Some(Rect::from_min_size(
                Pos2::new(172.0, 162.0),
                Vec2::new(124.0, 28.0),
            )),
        }
    }

    #[test]
    fn selection_popover_dismisses_on_scroll_and_outside_click() {
        let ctx = egui::Context::default();

        // Wheel scroll immediately dismisses the popover.
        let mut state = sample_selection();
        let raw_scroll = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
            events: vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -48.0),
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(raw_scroll, |ctx| {
            show_selection_popover(ctx, &mut state);
        });
        assert!(
            state.active.is_none() && state.last_rect.is_none(),
            "mouse wheel scroll must dismiss selection popover"
        );

        // Pointer click outside the popover rect dismisses it immediately.
        let mut state = sample_selection();
        let raw_click = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
            events: vec![
                egui::Event::PointerMoved(Pos2::new(40.0, 40.0)),
                egui::Event::PointerButton {
                    pos: Pos2::new(40.0, 40.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(raw_click, |ctx| {
            show_selection_popover(ctx, &mut state);
        });
        assert!(
            state.active.is_none() && state.last_rect.is_none(),
            "clicking outside popover must dismiss it"
        );
    }

    #[test]
    fn thinking_trace_modal_renders_semantic_titles_without_round_n() {
        let ctx = egui::Context::default();
        let mut popup = ChatPopup::ThinkingTrace {
            title: "Thinking Trace".into(),
            model: "gemini-2.5-pro".into(),
            segments: vec![ThinkingSegment {
                round: 1,
                text: "**Initial Success & a Quick Fix**\n\nVerified top-bar layout.".into(),
                duration_ms: Some(27_600),
            }],
            segment_titles: vec!["Initial Success & a Quick Fix".into()],
            total_ms: 27_600,
        };
        let mut cache = ArtifactImageCache::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        };
        let out = {
            let _ = ctx.run(raw.clone(), |ctx| {
                let _ = show_popup(ctx, &mut popup, None, &mut cache);
            });
            ctx.run(raw, |ctx| {
                let _ = show_popup(ctx, &mut popup, None, &mut cache);
            })
        };
        let painted = format!("{:?}", out.shapes);
        assert!(
            !painted.contains("Round 1"),
            "modal must not render Round 1"
        );
        assert!(painted.contains("Initial Success & a Quick Fix"));
        assert!(painted.contains("words"));
        assert!(painted.contains("27.6s"));
    }

    #[test]
    fn file_viewer_clips_long_lines_inside_the_code_well() {
        let filler = "line\n".repeat(80);
        let long = format!("short\n{}\n\tindented\n{filler}", "x".repeat(600));
        let mut popup = ChatPopup::FileViewer {
            path: "AGENTS.md".into(),
            target_line: None,
            content: Some(long),
            error: None,
            sel_start: None,
            sel_end: None,
            fresh: true,
        };
        let ctx = egui::Context::default();
        let mut cache = ArtifactImageCache::default();
        let mut out = None;
        for frame in 0..30 {
            out = Some(ctx.run(
                egui::RawInput {
                    time: Some(frame as f64 * 0.05),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1480.0, 705.0))),
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_popup(ctx, &mut popup, None, &mut cache);
                },
            ));
        }
        let shapes = out.unwrap().shapes;
        let well = shapes
            .iter()
            .find_map(|c| match &c.shape {
                egui::Shape::Rect(r) if r.fill == palette::INSET_BG && r.rect.height() > 40.0 => {
                    Some(r.rect)
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                let fills: Vec<_> = shapes
                    .iter()
                    .filter_map(|c| match &c.shape {
                        egui::Shape::Rect(r) => Some((r.fill, r.rect)),
                        _ => None,
                    })
                    .collect();
                panic!("code well missing: {fills:?}")
            });
        let long_line = shapes
            .iter()
            .find(
                |c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text().starts_with("xxxx")),
            )
            .expect("long line painted");
        // Inside the well's 8 pt padding on the left, and clear of the vertical bar lane.
        let inner = well.shrink(8.0);
        let bar_lane = egui::style::ScrollStyle::solid().allocated_width();
        let clip = long_line.clip_rect;
        assert!(
            clip.left() >= inner.left() - 0.5,
            "code leaks left of the gutter: clip {clip:?} inner {inner:?}"
        );
        assert!(
            clip.right() <= inner.right() - bar_lane + 0.5,
            "code paints under the scrollbar: clip {clip:?} inner {inner:?}"
        );
        assert!(
            clip.bottom() <= inner.bottom() - bar_lane + 0.5,
            "code paints under the horizontal bar: clip {clip:?} inner {inner:?}"
        );
        assert!(
            shapes.iter().any(
                |c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text() == "    indented")
            ),
            "tabs expand to spaces"
        );
    }

    #[test]
    fn a_newly_opened_file_starts_at_line_one() {
        let text: String = (1..=200)
            .map(|n| {
                format!(
                    "row{n}
"
                )
            })
            .collect();
        let open = || ChatPopup::open_file(None, "README.md".into(), None);
        let viewer = |text: &str| {
            let mut p = open();
            if let ChatPopup::FileViewer { content, error, .. } = &mut p {
                *content = Some(text.to_string());
                *error = None;
            }
            p
        };
        let ctx = egui::Context::default();
        let frame = |ctx: &egui::Context, popup: &mut ChatPopup, n: u32, wheel: bool| {
            let mut events = Vec::new();
            if wheel {
                events.push(egui::Event::PointerMoved(Pos2::new(740.0, 350.0)));
                events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -4000.0),
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut cache = ArtifactImageCache::default();
            ctx.run(
                egui::RawInput {
                    time: Some(n as f64 * 0.05),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1480.0, 705.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_popup(ctx, popup, None, &mut cache);
                },
            )
        };
        let paints = |out: &egui::FullOutput, want: &str| {
            out.shapes
                .iter()
                .any(|c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text() == want))
        };
        let mut first = viewer(&text);
        let mut last = None;
        for n in 0..40 {
            last = Some(frame(&ctx, &mut first, n, n > 2 && n < 20));
        }
        assert!(
            !paints(last.as_ref().unwrap(), "row1"),
            "first viewer scrolled away"
        );

        let mut second = viewer(&text);
        let mut out = None;
        for n in 40..45 {
            out = Some(frame(&ctx, &mut second, n, false));
        }
        assert!(
            paints(out.as_ref().unwrap(), "row1"),
            "reopened viewer starts at the top"
        );
    }

    #[test]
    fn errored_or_loading_viewer_leaves_a_text_box_over_it_focused() {
        // A text box drawn over the viewer (Settings) keeps typing while the viewer has no
        // lines; once a file's content arrives the viewer takes the keyboard once.
        let ctx = egui::Context::default();
        let mut cache = ArtifactImageCache::default();
        let mut draft = String::new();
        let mut frame = |popup: &mut ChatPopup, n: u32, draft: &mut String| {
            let events = if n > 0 {
                vec![egui::Event::Text("k".into())]
            } else {
                Vec::new()
            };
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(n as f64 * 0.05),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1480.0, 705.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_popup(ctx, popup, None, &mut cache);
                    egui::Area::new(egui::Id::new("over_viewer"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(Pos2::new(20.0, 20.0))
                        .show(ctx, |ui| {
                            let r = ui.text_edit_singleline(draft);
                            if n == 0 {
                                r.request_focus();
                            }
                        });
                },
            );
        };
        let mut errored = ChatPopup::open_file(None, "missing.md".into(), None);
        if let ChatPopup::FileViewer { error, .. } = &mut errored {
            *error = Some("file not found".into());
        }
        for n in 0..7 {
            frame(&mut errored, n, &mut draft);
        }
        assert_eq!(draft, "kkkkkk", "errored viewer stole focus");

        let mut loading = ChatPopup::open_file(None, "README.md".into(), None);
        if let ChatPopup::FileViewer { content, error, .. } = &mut loading {
            (*content, *error) = (None, None);
        }
        draft.clear();
        for n in 0..4 {
            frame(&mut loading, n, &mut draft);
        }
        assert_eq!(draft, "kkk", "loading viewer stole focus");
        if let ChatPopup::FileViewer { content, .. } = &mut loading {
            *content = Some("line one\nline two\n".into());
        }
        frame(&mut loading, 4, &mut draft);
        assert_eq!(draft, "kkk", "loaded viewer takes the keyboard once");
        assert!(!ctx.memory(|m| m.focused().is_some()));
    }

    #[test]
    fn file_viewer_close_button_closes_it() {
        for ppp in [1.0_f32, 1.25, 1.5] {
            file_viewer_close_at_scale(ppp);
        }
    }

    fn file_viewer_close_at_scale(ppp: f32) {
        let text = include_str!("../../../../README.md").to_string();
        let mut popup = ChatPopup::open_file(None, "README.md".into(), None);
        if let ChatPopup::FileViewer { content, error, .. } = &mut popup {
            *content = Some(text);
            *error = None;
        }
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(ppp);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 1152.0));
        let run = |popup: &mut ChatPopup, n: u32, events: Vec<egui::Event>| {
            let mut cache = ArtifactImageCache::default();
            let mut out = PopupOutput::default();
            let full = ctx.run(
                egui::RawInput {
                    time: Some(n as f64 * 0.05),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| out = show_popup(ctx, popup, None, &mut cache),
            );
            (full, out)
        };
        let mut last = None;
        for n in 0..10 {
            last = Some(run(&mut popup, n, Vec::new()).0);
        }
        let find_pill = |full: &egui::FullOutput| {
            full.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Rect(r)
                        if r.fill == palette::SURFACE_2
                            && r.rect.height() < 30.0
                            && r.rect.width() < 40.0 =>
                    {
                        Some(r.rect)
                    }
                    _ => None,
                })
                .min_by(|a, b| {
                    a.top()
                        .total_cmp(&b.top())
                        .then(b.right().total_cmp(&a.right()))
                })
        };
        let mut seen = Vec::new();
        for n in 100..106 {
            let full = run(&mut popup, n, Vec::new()).0;
            seen.push(find_pill(&full).map(|r| r.min));
        }
        assert!(
            seen.windows(2).all(|w| w[0] == w[1]),
            "close pill moves between frames (ppp {ppp}): {seen:?}"
        );
        // The close pill: the right-most small SURFACE_2 rect in the header row.
        let pill = last
            .unwrap()
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Rect(r)
                    if r.fill == palette::SURFACE_2
                        && r.rect.height() < 30.0
                        && r.rect.width() < 40.0 =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
            .min_by(|a, b| {
                a.top()
                    .total_cmp(&b.top())
                    .then(b.right().total_cmp(&a.right()))
            })
            .expect("close pill painted");
        let at = pill.center();
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut closed = false;
        // Hover long enough for the "Close (Esc)" tooltip to show, as a person would.
        let mut hover = vec![vec![egui::Event::PointerMoved(at)]];
        hover.extend((0..30).map(|_| Vec::new()));
        for (n, events) in hover
            .into_iter()
            .chain([vec![press(true)], vec![press(false)], vec![]])
            .enumerate()
        {
            closed |= run(&mut popup, 10 + n as u32, events).1.close;
        }
        assert!(
            closed,
            "clicking x at {at:?} closes the file viewer (ppp {ppp})"
        );
    }
}
