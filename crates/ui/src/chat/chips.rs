// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Structured 7-kind Context Chip Shelf above the chat composer.
//!
//! Supports `File`, `MemoryRange`, `Region`, `Symbol`, `IrNode`, `ReviewRev`, and `Target`
//! chips with dark-neon color coding, truncated labels + hover tooltips, one-click removal,
//! drag-and-drop file attachment, large multi-line paste conversion, `@` mention attachment,
//! cross-tab `Ask Agent` extraction, and prompt/attachment serialization.

use super::client::OutgoingAttachment;
use super::palette;
use crate::theme::Tokens;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, RichText, Sense, Ui, Vec2,
};
use serde::Serialize;
#[cfg(test)]
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// Multi-line pastes exceeding this many lines are converted into a compact snippet chip.
pub const PASTE_SNIPPET_LINE_THRESHOLD: usize = 12;
const CHIP_LABEL_MAX_CHARS: usize = 28;
#[cfg(test)]
const SHELF_RESERVED_H: f32 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChipKind {
    File,
    MemoryRange,
    Region,
    Symbol,
    IrNode,
    ReviewRev,
    Target,
    /// Code selection excerpt (`⌖ file :start–end`) rendered in violet tint.
    Selection,
    /// A picture sent to the model (pasted, dropped or picked).
    Image,
}

impl ChipKind {
    #[cfg(test)]
    pub const ALL: [ChipKind; 7] = [
        ChipKind::File,
        ChipKind::MemoryRange,
        ChipKind::Region,
        ChipKind::Symbol,
        ChipKind::IrNode,
        ChipKind::ReviewRev,
        ChipKind::Target,
    ];

    pub fn tag(self) -> &'static str {
        match self {
            ChipKind::File => "file",
            ChipKind::MemoryRange => "mem",
            ChipKind::Region => "region",
            ChipKind::Symbol => "sym",
            ChipKind::IrNode => "ir",
            ChipKind::ReviewRev => "rev",
            ChipKind::Target => "target",
            ChipKind::Selection => "sel",
            ChipKind::Image => "image",
        }
    }

    pub fn accent(self, _t: &Tokens) -> Color32 {
        match self {
            ChipKind::File | ChipKind::Region | ChipKind::Image => palette::TEAL_TEXT,
            ChipKind::MemoryRange | ChipKind::Target => palette::AMBER_TEXT,
            ChipKind::Symbol | ChipKind::IrNode | ChipKind::Selection => palette::VIOLET_TEXT,
            ChipKind::ReviewRev => palette::GREEN_TEXT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextChip {
    pub kind: ChipKind,
    pub label: String,
    pub detail: String,
    pub payload: String,
    /// A real file or image sent as an `attachments[]` entry instead of prompt text.
    pub attachment: Option<OutgoingAttachment>,
}

/// Composer-side attachment limits (the host enforces the same ones).
pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_FILE_BYTES: usize = 256 * 1024;

/// Image media type from magic bytes (PNG, JPEG, GIF, WebP).
pub fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn human_bytes(n: usize) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

impl ContextChip {
    #[cfg(test)]
    pub fn new(kind: ChipKind, label: impl Into<String>, payload: impl Into<String>) -> Self {
        let label = label.into();
        let payload = payload.into();
        Self {
            kind,
            detail: payload.clone(),
            label,
            payload,
            attachment: None,
        }
    }

    pub fn with_detail(
        kind: ChipKind,
        label: impl Into<String>,
        detail: impl Into<String>,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            label: label.into(),
            detail: detail.into(),
            payload: payload.into(),
            attachment: None,
        }
    }

    /// Creates a structured violet `Selection` chip (`⌖ file :start–end`) storing the excerpt.
    pub fn from_selection(path: &str, start_line: usize, end_line: usize, code: String) -> Self {
        let fname = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(path);
        let label = format!("{fname}:{start_line}–{end_line}");
        let detail = format!("{path}:{start_line}:{end_line}");
        Self::with_detail(ChipKind::Selection, label, detail, code)
    }

    /// Extracts a `ChatSelectionAttachment` if this chip is a `ChipKind::Selection`.
    pub fn to_selection_attachment(&self) -> Option<super::client::ChatSelectionAttachment> {
        if self.kind != ChipKind::Selection {
            return None;
        }
        let mut parts = self.detail.rsplitn(3, ':');
        let end_line = parts.next()?.parse::<usize>().ok()?;
        let start_line = parts.next()?.parse::<usize>().ok()?;
        let path = parts.next()?.to_string();
        Some(super::client::ChatSelectionAttachment {
            path,
            start_line,
            end_line,
            code: self.payload.clone(),
        })
    }

    /// A chip that sends `att` as a real attachment.
    pub fn from_attachment(att: OutgoingAttachment) -> Self {
        let label = att.label();
        let (kind, detail) = match &att {
            OutgoingAttachment::WorkspaceFile { path } => {
                (ChipKind::File, format!("{path} (workspace file)"))
            }
            OutgoingAttachment::File {
                media_type, data, ..
            } => (
                ChipKind::File,
                format!(
                    "{label} · {media_type} · {} (from disk)",
                    human_bytes(data.len())
                ),
            ),
            OutgoingAttachment::Image {
                media_type, data, ..
            } => (
                ChipKind::Image,
                format!("{label} · {media_type} · {}", human_bytes(data.len())),
            ),
        };
        Self {
            kind,
            payload: label.clone(),
            label,
            detail,
            attachment: Some(att),
        }
    }

    /// A chip for a file's bytes: an image (PNG, JPEG, GIF, WebP up to 4 MiB) or a file up to
    /// 256 KiB. `Err` explains why it cannot be attached.
    pub fn from_file_bytes(name: &str, bytes: Vec<u8>) -> Result<Self, String> {
        let label = Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(name)
            .to_string();
        if let Some(media_type) = sniff_image(&bytes) {
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(format!("{label} is larger than 4 MiB"));
            }
            return Ok(Self::from_attachment(OutgoingAttachment::Image {
                label,
                media_type: media_type.into(),
                data: Arc::new(bytes),
            }));
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(format!("{label} is larger than 256 KiB"));
        }
        let media_type = if std::str::from_utf8(&bytes).is_ok() && !bytes.contains(&0) {
            "text/plain"
        } else {
            "application/octet-stream"
        };
        Ok(Self::from_attachment(OutgoingAttachment::File {
            label,
            media_type: media_type.into(),
            data: Arc::new(bytes),
        }))
    }

    /// A chip for a dropped or picked file. Files inside `workspace_root` go by their
    /// project path (the host reads them in place); others are read and uploaded.
    pub fn from_dropped_path(path: &Path, workspace_root: Option<&Path>) -> Result<Self, String> {
        if let Some(rel) = workspace_root.and_then(|root| workspace_rel(root, path)) {
            return Ok(Self::from_attachment(OutgoingAttachment::WorkspaceFile {
                path: rel,
            }));
        }
        let name = path.display().to_string();
        let meta = std::fs::metadata(path).map_err(|e| format!("{name}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{name} is not a file"));
        }
        if meta.len() as usize > MAX_IMAGE_BYTES {
            return Err(format!("{name} is larger than 4 MiB"));
        }
        let bytes = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
        Self::from_file_bytes(&name, bytes)
    }

    /// A chip for a clipboard picture (`rgba` is straight RGBA, `width` x `height`), encoded
    /// as PNG.
    pub fn from_clipboard_image(
        rgba: &[u8],
        width: usize,
        height: usize,
        n: usize,
    ) -> Result<Self, String> {
        let png = encode_png(rgba, width, height).ok_or("could not read the clipboard image")?;
        if png.len() > MAX_IMAGE_BYTES {
            return Err("the pasted image is larger than 4 MiB".into());
        }
        Ok(Self::from_attachment(OutgoingAttachment::Image {
            label: format!("pasted-image-{n}.png"),
            media_type: "image/png".into(),
            data: Arc::new(png),
        }))
    }

    /// Converts a large multi-line paste (> `PASTE_SNIPPET_LINE_THRESHOLD` lines) into a chip.
    pub fn from_pasted_snippet(text: &str) -> Option<Self> {
        let line_count = text.lines().count();
        if line_count <= PASTE_SNIPPET_LINE_THRESHOLD {
            return None;
        }
        let first_non_empty = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("snippet");
        let preview = truncate_chars(first_non_empty, 48);
        Some(Self::with_detail(
            ChipKind::File,
            format!("snippet ({line_count} lines)"),
            format!("{line_count} lines: {preview}"),
            text.to_string(),
        ))
    }

    /// Maps an `@` popover insert token (`[file ...]`, `[region ...]`, etc.) to a chip.
    pub fn from_mention_pick(row_label: &str, insert: &str) -> Option<Self> {
        let trimmed = insert.trim();
        let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
        let (tag, rest) = inner.split_once(' ')?;
        let kind = match tag {
            "file" => ChipKind::File,
            "region" => ChipKind::Region,
            "symbol" => ChipKind::Symbol,
            "ir" => ChipKind::IrNode,
            "target" => ChipKind::Target,
            "mem" => ChipKind::MemoryRange,
            "rev" => ChipKind::ReviewRev,
            _ => return None,
        };
        let label = if row_label.trim().is_empty() {
            rest.trim()
        } else {
            row_label.trim()
        };
        let mut chip = Self::with_detail(kind, label, rest.trim(), trimmed);
        let path = rest.trim();
        if kind == ChipKind::File && !path.is_empty() && !path.contains(char::is_whitespace) {
            chip.attachment = Some(OutgoingAttachment::WorkspaceFile {
                path: path.to_string(),
            });
        }
        Some(chip)
    }

    /// Extracts a structured `MemoryRange` or `ReviewRev` chip from cross-tab `Ask Agent` text.
    pub fn from_ask_agent_text(text: &str) -> Option<Self> {
        // Look for an explicit hex range `0x.....0x...` or single hex address `0x...`.
        for word in
            text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '`'))
        {
            let w = word.trim_matches(|c: char| matches!(c, '.' | ':' | '[' | ']'));
            if let Some((start, end)) = w.split_once("..") {
                if is_hex_addr(start) && is_hex_addr(end) {
                    return Some(Self::with_detail(
                        ChipKind::MemoryRange,
                        format!("{start}..{end}"),
                        format!("Memory range {start}..{end}"),
                        format!("{start}..{end}"),
                    ));
                }
            }
            if is_hex_addr(w) {
                return Some(Self::with_detail(
                    ChipKind::MemoryRange,
                    w.to_string(),
                    format!("Memory address {w}"),
                    w.to_string(),
                ));
            }
        }
        // Fallback: `Rev #N` reference.
        if let Some(pos) = text.find("Rev #").or_else(|| text.find("rev #")) {
            let rest = &text[pos + 5..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let label = format!("Rev #{digits}");
                return Some(Self::with_detail(
                    ChipKind::ReviewRev,
                    label.clone(),
                    format!("Review revision #{digits}"),
                    label,
                ));
            }
        }
        None
    }

    #[cfg(test)]
    pub fn to_attachment_json(&self) -> Value {
        json!({
            "kind": self.kind.tag(),
            "label": self.label,
            "payload": self.payload,
        })
    }
}

/// `path` relative to `root` with `/` separators, when it lies inside `root`.
pub fn workspace_rel(root: &Path, path: &Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    let full = path.canonicalize().ok()?;
    let rel = full.strip_prefix(&root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// PNG bytes for a straight-alpha RGBA buffer.
pub fn encode_png(rgba: &[u8], width: usize, height: usize) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return None;
    }
    let img = image::RgbaImage::from_raw(width as u32, height as u32, rgba.to_vec())?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

fn is_hex_addr(s: &str) -> bool {
    let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) else {
        return false;
    };
    (4..=16).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[derive(Debug, Clone, Default)]
pub struct ChipShelf {
    pub chips: Vec<ContextChip>,
}

impl ChipShelf {
    pub fn push(&mut self, chip: ContextChip) {
        if self.chips.iter().any(|c| {
            // A selection's label is only the file name and range; two files with the
            // same name differ in their full path (`detail`).
            c.kind == chip.kind
                && c.label == chip.label
                && (chip.kind != ChipKind::Selection || c.detail == chip.detail)
        }) {
            return;
        }
        self.chips.push(chip);
    }

    pub fn remove(&mut self, idx: usize) {
        if idx < self.chips.len() {
            self.chips.remove(idx);
        }
    }

    pub fn clear(&mut self) {
        self.chips.clear();
    }

    /// Chips that travel as real attachments.
    pub fn outgoing(&self) -> Vec<OutgoingAttachment> {
        self.chips
            .iter()
            .filter_map(|c| c.attachment.clone())
            .collect()
    }

    pub fn attachment_count(&self) -> usize {
        self.chips.iter().filter(|c| c.attachment.is_some()).count()
    }

    /// Adds an attachment chip unless the per-message limit is reached (`Err` says so).
    pub fn push_attachment(&mut self, chip: ContextChip) -> Result<(), String> {
        if chip.attachment.is_some() && self.attachment_count() >= MAX_ATTACHMENTS {
            return Err(format!("at most {MAX_ATTACHMENTS} attachments per message"));
        }
        self.push(chip);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.chips.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chips.is_empty()
    }

    #[cfg(test)]
    pub fn reserved_height(&self) -> f32 {
        if self.chips.is_empty() {
            0.0
        } else {
            SHELF_RESERVED_H
        }
    }

    /// Serializes attached chips as structured JSON objects (`kind`, `label`, `payload`).
    #[cfg(test)]
    pub fn to_attachments_json(&self) -> Vec<Value> {
        self.chips
            .iter()
            .map(ContextChip::to_attachment_json)
            .collect()
    }

    /// Formats attached chips together with `user_text` for send/queue/steer delivery.
    pub fn format_for_prompt(&self, user_text: &str) -> String {
        let trimmed = user_text.trim();
        if self.chips.iter().all(|c| c.attachment.is_some()) {
            return trimmed.to_string();
        }
        let mut lines = Vec::with_capacity(self.chips.len() + 2);
        // Attachment chips travel as `attachments[]`, not as prompt text.
        for chip in self.chips.iter().filter(|c| c.attachment.is_none()) {
            if chip.payload.contains('\n') {
                // A selection names its full path and range (its label has only the file
                // name); the fence outlasts any backtick run in the code.
                let label = match chip.to_selection_attachment() {
                    Some(s) => format!("{}:{}\u{2013}{}", s.path, s.start_line, s.end_line),
                    None => chip.label.clone(),
                };
                let ticks = chip
                    .payload
                    .split(|c| c != '`')
                    .map(str::len)
                    .max()
                    .unwrap_or(0);
                let fence = "`".repeat(ticks.max(2) + 1);
                lines.push(format!(
                    "[attached {}: {label}]\n{fence}\n{}\n{fence}",
                    chip.kind.tag(),
                    chip.payload
                ));
            } else {
                lines.push(format!("[attached {}: {}]", chip.kind.tag(), chip.payload));
            }
        }
        if !trimmed.is_empty() {
            lines.push(String::new());
            lines.push(trimmed.to_string());
        }
        lines.join("\n")
    }

    /// Renders the horizontal-wrapped removable chip shelf above the composer.
    #[cfg(test)]
    pub fn show(&mut self, ui: &mut Ui, t: &Tokens) {
        if self.chips.is_empty() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.spacing_mut().item_spacing.y = 4.0;
            self.show_inline(ui, t);
        });
    }

    /// Renders removable context chips inline inside `.composer-shelf` `.ctx-group` (flat
    /// `SURFACE_2` pills; `Selection` chips use `VIOLET_TINT` with vector crosshair icon).
    pub fn show_inline(&mut self, ui: &mut Ui, t: &Tokens) {
        if self.chips.is_empty() {
            return;
        }
        let mut remove_idx: Option<usize> = None;
        for (idx, chip) in self.chips.iter().enumerate() {
            let accent = chip.kind.accent(t);
            let display_label = truncate_chars(&chip.label, CHIP_LABEL_MAX_CHARS);
            let tip = if chip.detail.is_empty() {
                format!("{}: {}", chip.kind.tag(), chip.label)
            } else {
                format!("{}: {}", chip.kind.tag(), chip.detail)
            };
            let is_sel = chip.kind == ChipKind::Selection;
            let fill = if is_sel {
                palette::VIOLET_TINT
            } else {
                palette::SURFACE_2
            };
            let label_col = if is_sel {
                palette::VIOLET_TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            Frame::NONE
                .fill(fill)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if is_sel {
                            let (ic_r, _) =
                                ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                            palette::paint_glyph_icon(
                                ui.painter(),
                                ic_r.center(),
                                palette::GlyphIcon::Target,
                                palette::VIOLET_TEXT,
                            );
                        } else if chip.kind == ChipKind::File && chip.attachment.is_some() {
                            let (ic_r, _) =
                                ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                            crate::icons::paint_file_icon(ui.painter(), ic_r.center(), accent);
                        } else if chip.kind == ChipKind::Image {
                            let (ic_r, _) =
                                ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                            paint_image_glyph(ui.painter(), ic_r.center(), accent);
                        } else if chip.kind != ChipKind::File {
                            ui.label(
                                RichText::new(chip.kind.tag())
                                    .font(FontId::monospace(10.0))
                                    .color(accent),
                            );
                        }
                        ui.add(
                            Label::new(
                                RichText::new(&display_label)
                                    .font(FontId::monospace(11.0))
                                    .color(label_col),
                            )
                            .sense(Sense::hover()),
                        )
                        .on_hover_text(&tip);
                        let (x_r, x_resp) =
                            ui.allocate_exact_size(Vec2::splat(12.0), Sense::click());
                        let x_resp = x_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(if chip.attachment.is_some() {
                                "Remove attachment"
                            } else {
                                "Remove attached context"
                            });
                        if ui.is_rect_visible(x_r) {
                            let x_col = if x_resp.hovered() {
                                palette::TEXT_HEADING
                            } else if is_sel {
                                palette::VIOLET_TEXT.gamma_multiply(0.75)
                            } else {
                                palette::TEXT_MUTED
                            };
                            palette::paint_glyph_icon(
                                ui.painter(),
                                x_r.center(),
                                palette::GlyphIcon::Close,
                                x_col,
                            );
                        }
                        if x_resp.clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                });
        }
        if let Some(idx) = remove_idx {
            self.remove(idx);
        }
    }
}

/// A small picture glyph (frame, sun, hill) for image chips.
pub fn paint_image_glyph(p: &egui::Painter, c: egui::Pos2, col: Color32) {
    let r = egui::Rect::from_center_size(c, Vec2::new(11.0, 9.0));
    p.rect_stroke(
        r,
        CornerRadius::same(2),
        egui::Stroke::new(1.1_f32, col),
        egui::StrokeKind::Inside,
    );
    p.circle_filled(r.left_top() + Vec2::new(3.4, 3.0), 1.1, col);
    p.add(egui::Shape::line(
        vec![
            r.left_bottom() + Vec2::new(1.5, -1.5),
            r.center() + Vec2::new(-0.5, 0.8),
            r.right_bottom() + Vec2::new(-1.5, -1.5),
        ],
        egui::Stroke::new(1.1_f32, col),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_seven_chip_kinds_render_serialize_and_remove() {
        let t = Tokens::default();
        let mut shelf = ChipShelf::default();
        for kind in ChipKind::ALL {
            shelf.push(ContextChip::new(
                kind,
                format!("sample_{}", kind.tag()),
                format!("payload_{}", kind.tag()),
            ));
        }
        assert_eq!(shelf.len(), 7);
        assert!(shelf.reserved_height() > 0.0);

        // Deduping ignores duplicate (kind, label).
        shelf.push(ContextChip::new(ChipKind::File, "sample_file", "dup"));
        assert_eq!(shelf.len(), 7);
        // Same-named files with the same range are two selections; the same one is not.
        let mut sel = ChipShelf::default();
        sel.push(ContextChip::from_selection("a/lib.rs", 1, 2, "x".into()));
        sel.push(ContextChip::from_selection("b/lib.rs", 1, 2, "y".into()));
        sel.push(ContextChip::from_selection("a/lib.rs", 1, 2, "x".into()));
        assert_eq!(sel.len(), 2);
        // In the prompt each names its full path, and code with a fence in it stays inside.
        let mut sel = ChipShelf::default();
        sel.push(ContextChip::from_selection(
            "a/lib.rs",
            1,
            2,
            "x\n```\ny".into(),
        ));
        let prompt = sel.format_for_prompt("why?");
        assert!(prompt.contains("a/lib.rs:1\u{2013}2"), "{prompt}");
        assert!(prompt.contains("\n````\nx\n```\ny\n````"), "{prompt}");

        let attachments = shelf.to_attachments_json();
        assert_eq!(attachments.len(), 7);
        assert_eq!(attachments[0]["kind"], "file");
        assert_eq!(attachments[1]["kind"], "mem");
        assert_eq!(attachments[5]["kind"], "rev");

        let prompt = shelf.format_for_prompt("Explain this patch");
        assert!(prompt.contains("[attached file: payload_file]"));
        assert!(prompt.contains("[attached target: payload_target]"));
        assert!(prompt.ends_with("Explain this patch"));

        // Headless render smoke test.
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                shelf.show(ui, &t);
            });
        });

        shelf.remove(0);
        assert_eq!(shelf.len(), 6);
        shelf.clear();
        assert!(shelf.is_empty());
        assert_eq!(shelf.reserved_height(), 0.0);
    }

    #[test]
    fn attachment_chips_travel_as_attachments_not_prompt_text() {
        let mut shelf = ChipShelf::default();
        let png = b"\x89PNG\r\n\x1a\n....".to_vec();
        let img = ContextChip::from_file_bytes("C:/shots/crash.png", png.clone()).unwrap();
        assert_eq!(img.kind, ChipKind::Image);
        assert_eq!(img.label, "crash.png");
        shelf.push_attachment(img).unwrap();
        let txt = ContextChip::from_file_bytes("notes.txt", b"guard the loop".to_vec()).unwrap();
        assert_eq!(txt.kind, ChipKind::File);
        shelf.push_attachment(txt).unwrap();
        let ws = ContextChip::from_mention_pick("bugsum.c", "[file src/bugsum.c]").unwrap();
        assert_eq!(
            ws.attachment,
            Some(OutgoingAttachment::WorkspaceFile {
                path: "src/bugsum.c".into()
            })
        );
        shelf.push(ws);
        shelf.push(ContextChip::new(
            ChipKind::MemoryRange,
            "0x10..0x20",
            "0x10..0x20",
        ));

        let out = shelf.outgoing();
        assert_eq!(out.len(), 3);
        let json = out[0].to_json();
        assert_eq!(json["kind"], "image");
        assert_eq!(json["encoding"], "base64");
        assert_eq!(
            super::super::client::base64_decode(json["data"].as_str().unwrap()).unwrap(),
            png
        );
        assert_eq!(out[2].to_json()["kind"], "workspace_file");

        // Only the non-attachment chip is written into the prompt.
        let prompt = shelf.format_for_prompt("look");
        assert!(prompt.contains("[attached mem: 0x10..0x20]"));
        assert!(!prompt.contains("crash.png") && !prompt.contains("bugsum.c"));

        // Limits.
        assert!(
            ContextChip::from_file_bytes("big.log", vec![b'a'; MAX_FILE_BYTES + 1])
                .unwrap_err()
                .contains("256 KiB")
        );
        for i in 0..MAX_ATTACHMENTS {
            let _ = shelf.push_attachment(
                ContextChip::from_file_bytes(&format!("f{i}.txt"), b"x".to_vec()).unwrap(),
            );
        }
        assert_eq!(shelf.attachment_count(), MAX_ATTACHMENTS);
        assert!(shelf
            .push_attachment(ContextChip::from_file_bytes("one-more.txt", b"x".to_vec()).unwrap())
            .unwrap_err()
            .contains("at most 8"));
    }

    #[test]
    fn paste_drop_mention_and_ask_agent_create_structured_chips() {
        // Short paste stays inline; >12-line paste becomes a snippet chip.
        assert!(ContextChip::from_pasted_snippet("line1\nline2").is_none());
        let big = (1..=15)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let snippet = ContextChip::from_pasted_snippet(&big).expect("snippet chip");
        assert_eq!(snippet.kind, ChipKind::File);
        assert_eq!(snippet.label, "snippet (15 lines)");

        // Dropped file path (missing file: a clear error, no chip).
        assert!(ContextChip::from_dropped_path(Path::new("/no/such/target.bin"), None).is_err());

        // Mention pick.
        let mention = ContextChip::from_mention_pick("main", "[symbol main]").expect("sym chip");
        assert_eq!(mention.kind, ChipKind::Symbol);
        assert_eq!(mention.label, "main");

        // Ask Agent with hex range.
        let ask_mem = ContextChip::from_ask_agent_text("Inspect 0x401000..0x401040 for bounds")
            .expect("mem chip");
        assert_eq!(ask_mem.kind, ChipKind::MemoryRange);
        assert_eq!(ask_mem.label, "0x401000..0x401040");

        // Ask Agent with Rev #N.
        let ask_rev = ContextChip::from_ask_agent_text("Review Rev #5 diff").expect("rev chip");
        assert_eq!(ask_rev.kind, ChipKind::ReviewRev);
        assert_eq!(ask_rev.label, "Rev #5");
    }
}
