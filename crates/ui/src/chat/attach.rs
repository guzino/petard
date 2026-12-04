// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Chat attachments in the UI (issue #173): the composer's Attach menu actions (workspace
//! file picker, file from disk, paste image), and the preview a sent attachment opens from
//! the transcript.
//!
//! Background work (directory listings, the native file dialog, attachment downloads) runs on
//! worker threads and lands in shared slots the next frame reads.

use super::chips::{ContextChip, MAX_IMAGE_BYTES};
use super::client::{self, ChatAttachmentMeta};
use crate::activity::{self, Activity, ActivityKind};
use crate::theme::Tokens;
use eframe::egui::{self, RichText, Sense, TextureHandle, Ui, Vec2};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// What the composer's Attach menu asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachRequest {
    WorkspaceFile,
    DiskFile,
    PasteImage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

type Shared<T> = Arc<Mutex<Option<T>>>;

/// Browses the project (`GET /api/host/workspace/list`) to pick a file to attach.
#[derive(Debug, Clone, Default)]
pub struct WorkspacePicker {
    /// Project-relative directory shown (`""` is the root).
    pub dir: String,
    pub filter: String,
    listing: Shared<Result<Vec<DirEntry>, String>>,
    loaded_dir: Option<String>,
}

impl WorkspacePicker {
    pub fn new(ctx: &egui::Context) -> Self {
        let mut p = Self::default();
        p.load(ctx);
        p
    }

    fn load(&mut self, ctx: &egui::Context) {
        let slot: Shared<Result<Vec<DirEntry>, String>> = Arc::new(Mutex::new(None));
        self.listing = Arc::clone(&slot);
        self.loaded_dir = Some(self.dir.clone());
        let dir = if self.dir.is_empty() {
            ".".to_string()
        } else {
            self.dir.clone()
        };
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-attach-list".into())
            .spawn(move || {
                let res = client::list_workspace_dir(&dir).map(|entries| {
                    entries
                        .iter()
                        .filter_map(|e| {
                            Some(DirEntry {
                                name: e.get("name")?.as_str()?.to_string(),
                                is_dir: e.get("is_dir").and_then(Value::as_bool).unwrap_or(false),
                                size: e.get("size").and_then(Value::as_u64).unwrap_or(0),
                            })
                        })
                        .collect::<Vec<_>>()
                });
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn path_of(&self, name: &str) -> String {
        if self.dir.is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", self.dir)
        }
    }
}

/// Outcome of one frame of the picker dialog.
pub enum PickerOutcome {
    Open,
    Close,
    Picked(String),
}

/// Draws the workspace file picker as a kit dialog.
pub fn show_workspace_picker(
    ctx: &egui::Context,
    t: &Tokens,
    picker: &mut WorkspacePicker,
) -> PickerOutcome {
    let mut outcome = PickerOutcome::Open;
    let mut go_to: Option<String> = None;
    let listing = picker.listing.lock().ok().and_then(|g| g.clone());
    let modal = crate::shell::themed_modal(
        ctx,
        t,
        "chat_attach_workspace",
        "Attach workspace file",
        460.0,
        |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let up_enabled = !picker.dir.is_empty();
                if crate::shell::themed_icon_button(
                    ui,
                    t,
                    "Up one folder",
                    up_enabled,
                    |p, c, ink| {
                        crate::icons::paint_chevron(p, c, crate::icons::ChevronDir::Left, 9.0, ink)
                    },
                )
                .clicked()
                {
                    let parent = picker
                        .dir
                        .rsplit_once('/')
                        .map(|(p, _)| p.to_string())
                        .unwrap_or_default();
                    go_to = Some(parent);
                }
                let shown = if picker.dir.is_empty() {
                    "/".to_string()
                } else {
                    format!("/{}", picker.dir)
                };
                ui.label(RichText::new(shown).monospace().size(11.5).color(t.muted));
            });
            ui.add_space(4.0);
            crate::shell::themed_text_input(
                ui,
                t,
                "chat_attach_filter",
                &mut picker.filter,
                crate::shell::TextInputOptions::new("Filter this folder", ui.available_width())
                    .clearable(true),
            );
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("chat_attach_list")
                .min_scrolled_height(300.0)
                .max_height(300.0)
                .auto_shrink([false, false])
                .show(ui, |ui| match &listing {
                    None => {
                        ui.label(RichText::new("Loading...").size(12.0).color(t.muted));
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(e).size(12.0).color(t.danger));
                    }
                    Some(Ok(entries)) => {
                        let needle = picker.filter.trim().to_ascii_lowercase();
                        let mut sorted: Vec<&DirEntry> = entries
                            .iter()
                            .filter(|e| {
                                needle.is_empty() || e.name.to_ascii_lowercase().contains(&needle)
                            })
                            .collect();
                        sorted.sort_by_key(|e| (!e.is_dir, e.name.to_ascii_lowercase()));
                        if sorted.is_empty() {
                            ui.label(RichText::new("No files here").size(12.0).color(t.muted));
                        }
                        for e in sorted {
                            if let Some(name) = picker_row(ui, t, e) {
                                if e.is_dir {
                                    go_to = Some(picker.path_of(&name));
                                } else {
                                    outcome = PickerOutcome::Picked(picker.path_of(&name));
                                }
                            }
                        }
                    }
                });
        },
    );
    if let Some(dir) = go_to {
        picker.dir = dir;
        picker.filter.clear();
        picker.load(ctx);
    }
    if modal.close {
        outcome = PickerOutcome::Close;
    }
    outcome
}

/// One row: folder or file glyph, name, size. Returns the name when clicked.
fn picker_row(ui: &mut Ui, t: &Tokens, e: &DirEntry) -> Option<String> {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if resp.hovered() {
            p.rect_filled(rect, egui::CornerRadius::same(5), crate::shell::CONTROL_BG);
        }
        let ic = egui::pos2(rect.left() + 12.0, rect.center().y);
        let ink = if resp.hovered() { t.ink } else { t.muted };
        if e.is_dir {
            crate::icons::paint_folder_icon(p, ic, ink);
        } else {
            crate::icons::paint_file_icon(p, ic, ink);
        }
        p.text(
            egui::pos2(rect.left() + 26.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &e.name,
            egui::FontId::monospace(11.5),
            if resp.hovered() {
                t.ink
            } else {
                crate::chat::palette::TEXT_PRIMARY
            },
        );
        if !e.is_dir {
            p.text(
                egui::pos2(rect.right() - 8.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                super::chips::human_bytes(e.size as usize),
                egui::FontId::monospace(10.5),
                t.muted,
            );
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
        .then(|| e.name.clone())
}

/// Opens the native file dialog on a worker thread; the picked path lands in `slot`.
#[cfg(windows)]
pub fn spawn_disk_dialog(ctx: &egui::Context, slot: Shared<Vec<PathBuf>>) {
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("petard-attach-dialog".into())
        .spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Attach files")
                .pick_files()
                .unwrap_or_default();
            if let Ok(mut g) = slot.lock() {
                *g = Some(picked);
            }
            ctx.request_repaint();
        })
        .ok();
}

#[cfg(not(windows))]
pub fn spawn_disk_dialog(ctx: &egui::Context, _slot: Shared<Vec<PathBuf>>) {
    activity::post(
        ctx,
        Activity::new(
            ActivityKind::Warn,
            "File from disk is not available on this platform; drop the file on the composer",
        ),
    );
}

/// True when the system clipboard holds a picture.
pub fn clipboard_has_image() -> bool {
    arboard::Clipboard::new()
        .and_then(|mut c| c.get_image())
        .is_ok()
}

/// A chip for the picture on the clipboard, or why there is none.
pub fn paste_image_chip(n: usize) -> Result<ContextChip, String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("clipboard unavailable: {e}"))?;
    let img = cb
        .get_image()
        .map_err(|_| "the clipboard has no image".to_string())?;
    if img.bytes.len() > MAX_IMAGE_BYTES * 8 {
        return Err("the clipboard image is too large".into());
    }
    ContextChip::from_clipboard_image(&img.bytes, img.width, img.height, n)
}

/// Posts an attach failure to the activity feed.
pub fn warn(ctx: &egui::Context, message: impl Into<String>) {
    activity::post(ctx, Activity::new(ActivityKind::Error, message));
}

// ── Transcript preview ─────────────────────────────────────────────────────────────────

#[derive(Default)]
enum PreviewBody {
    #[default]
    Loading,
    Image(TextureHandle, [usize; 2]),
    Text(String),
    Unavailable(String),
}

/// A sent attachment opened from the transcript: image, text, or why it cannot be shown.
pub struct AttachmentPreview {
    pub meta: ChatAttachmentMeta,
    fetched: Shared<Result<Vec<u8>, String>>,
    body: PreviewBody,
}

impl std::fmt::Debug for AttachmentPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachmentPreview")
            .field("id", &self.meta.id)
            .finish()
    }
}

/// The Attach dialogs and previews the Agents page owns.
#[derive(Debug, Default)]
pub struct AttachUi {
    pub picker: Option<WorkspacePicker>,
    /// Paths chosen in the native dialog, waiting to be read.
    pub disk_pick: Shared<Vec<PathBuf>>,
    pub preview: Option<AttachmentPreview>,
}

impl AttachmentPreview {
    pub fn open(ctx: &egui::Context, meta: ChatAttachmentMeta) -> Self {
        let slot: Shared<Result<Vec<u8>, String>> = Arc::new(Mutex::new(None));
        let id = meta.id.clone();
        let fetch_slot = Arc::clone(&slot);
        let ctx2 = ctx.clone();
        std::thread::Builder::new()
            .name("petard-attach-fetch".into())
            .spawn(move || {
                let res = client::fetch_attachment(&id);
                if let Ok(mut g) = fetch_slot.lock() {
                    *g = Some(res);
                }
                ctx2.request_repaint();
            })
            .ok();
        Self {
            meta,
            fetched: slot,
            body: PreviewBody::Loading,
        }
    }

    fn settle(&mut self, ctx: &egui::Context) {
        if !matches!(self.body, PreviewBody::Loading) {
            return;
        }
        let Some(res) = self.fetched.lock().ok().and_then(|mut g| g.take()) else {
            return;
        };
        self.body = match res {
            Err(e) => PreviewBody::Unavailable(e),
            Ok(bytes) if self.meta.is_image() => match decode_image(&bytes) {
                Some((rgba, size)) => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
                    let tex = ctx.load_texture(
                        format!("chat_attachment_{}", self.meta.id),
                        img,
                        egui::TextureOptions::LINEAR,
                    );
                    PreviewBody::Image(tex, size)
                }
                None => PreviewBody::Unavailable(format!(
                    "{} preview is not supported; the model received the original.",
                    self.meta.media_type
                )),
            },
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => PreviewBody::Text(text),
                Err(_) => PreviewBody::Unavailable("Binary file; no preview.".into()),
            },
        };
    }
}

/// Decodes PNG bytes to RGBA (other formats show a note).
pub fn decode_image(bytes: &[u8]) -> Option<(Vec<u8>, [usize; 2])> {
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?;
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some((rgba.into_raw(), size))
}

/// Draws the preview dialog; `false` once the user closes it.
pub fn show_preview(ctx: &egui::Context, t: &Tokens, preview: &mut AttachmentPreview) -> bool {
    preview.settle(ctx);
    let title = preview.meta.label.clone();
    let info = format!(
        "{} · {}",
        if preview.meta.media_type.is_empty() {
            preview.meta.kind.as_str()
        } else {
            preview.meta.media_type.as_str()
        },
        super::chips::human_bytes(preview.meta.bytes as usize)
    );
    let modal = crate::shell::themed_modal(ctx, t, "chat_attach_preview", &title, 640.0, |ui| {
        ui.label(RichText::new(&info).size(11.5).color(t.muted));
        if let Some(path) = preview
            .meta
            .path
            .as_deref()
            .or(preview.meta.staged.as_deref())
        {
            ui.label(RichText::new(path).monospace().size(11.0).color(t.muted));
        }
        ui.add_space(6.0);
        match &preview.body {
            PreviewBody::Loading => {
                ui.label(RichText::new("Loading...").size(12.0).color(t.muted));
            }
            PreviewBody::Image(tex, size) => {
                let max = Vec2::new(ui.available_width(), 460.0);
                let s = Vec2::new(size[0] as f32, size[1] as f32);
                let scale = (max.x / s.x).min(max.y / s.y).min(1.0);
                ui.add(egui::Image::new((tex.id(), s * scale)));
            }
            PreviewBody::Text(text) => {
                egui::ScrollArea::both()
                    .id_salt("chat_attach_preview_text")
                    .max_height(420.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new(text).monospace().size(11.5).color(t.ink));
                    });
            }
            PreviewBody::Unavailable(why) => {
                ui.label(RichText::new(why).size(12.0).color(t.muted));
            }
        }
    });
    !modal.close
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_pixels_round_trip_through_png_into_an_image_chip() {
        let rgba: Vec<u8> = [255u8, 0, 0, 255].repeat(4);
        let chip = ContextChip::from_clipboard_image(&rgba, 2, 2, 1).expect("chip");
        assert_eq!(chip.kind, super::super::chips::ChipKind::Image);
        assert_eq!(chip.label, "pasted-image-1.png");
        let Some(client::OutgoingAttachment::Image {
            data, media_type, ..
        }) = chip.attachment
        else {
            panic!("image attachment")
        };
        assert_eq!(media_type, "image/png");
        let (back, size) = decode_image(&data).expect("decodes");
        assert_eq!(size, [2, 2]);
        assert_eq!(back, rgba);
    }
}
