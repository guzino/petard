// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Structured 7-kind Context Chip Shelf above the chat composer.
//!
//! Supports `File`, `MemoryRange`, `Region`, `Symbol`, `IrNode`, `ReviewRev`, and `Target`
//! chips with dark-neon color coding, truncated labels + hover tooltips, one-click removal,
//! drag-and-drop file attachment, large multi-line paste conversion, `@` mention attachment,
//! cross-tab `Ask Agent` extraction, and prompt/attachment serialization.

use super::palette;
use crate::theme::Tokens;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, RichText, Sense, Ui, Vec2,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

/// Multi-line pastes exceeding this many lines are converted into a compact snippet chip.
pub const PASTE_SNIPPET_LINE_THRESHOLD: usize = 12;
const CHIP_LABEL_MAX_CHARS: usize = 28;
#[allow(dead_code)]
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
        }
    }

    pub fn accent(self, _t: &Tokens) -> Color32 {
        match self {
            ChipKind::File | ChipKind::Region => palette::TEAL_TEXT,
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
}

impl ContextChip {
    pub fn new(kind: ChipKind, label: impl Into<String>, payload: impl Into<String>) -> Self {
        let label = label.into();
        let payload = payload.into();
        Self {
            kind,
            detail: payload.clone(),
            label,
            payload,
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

    /// Builds a `File` chip from a dropped file path.
    pub fn from_dropped_path(path: &Path) -> Self {
        let full = path.display().to_string();
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&full)
            .to_string();
        Self::with_detail(ChipKind::File, label, full.clone(), full)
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
        Some(Self::with_detail(kind, label, rest.trim(), trimmed))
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

    pub fn to_attachment_json(&self) -> Value {
        json!({
            "kind": self.kind.tag(),
            "label": self.label,
            "payload": self.payload,
        })
    }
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
        if self
            .chips
            .iter()
            .any(|c| c.kind == chip.kind && c.label == chip.label)
        {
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

    pub fn len(&self) -> usize {
        self.chips.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chips.is_empty()
    }

    #[allow(dead_code)]
    pub fn reserved_height(&self) -> f32 {
        if self.chips.is_empty() {
            0.0
        } else {
            SHELF_RESERVED_H
        }
    }

    /// Serializes attached chips as structured JSON objects (`kind`, `label`, `payload`).
    #[allow(dead_code)]
    pub fn to_attachments_json(&self) -> Vec<Value> {
        self.chips
            .iter()
            .map(ContextChip::to_attachment_json)
            .collect()
    }

    /// Formats attached chips together with `user_text` for send/queue/steer delivery.
    pub fn format_for_prompt(&self, user_text: &str) -> String {
        let trimmed = user_text.trim();
        if self.chips.is_empty() {
            return trimmed.to_string();
        }
        let mut lines = Vec::with_capacity(self.chips.len() + 2);
        for chip in &self.chips {
            if chip.payload.contains('\n') {
                lines.push(format!(
                    "[attached {}: {}]\n```\n{}\n```",
                    chip.kind.tag(),
                    chip.label,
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
    #[allow(dead_code)]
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
                            .on_hover_text("Remove attached context");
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

        // Dropped file path.
        let dropped = ContextChip::from_dropped_path(Path::new("/tmp/target.bin"));
        assert_eq!(dropped.kind, ChipKind::File);
        assert_eq!(dropped.label, "target.bin");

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
