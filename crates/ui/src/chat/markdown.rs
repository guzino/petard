// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Markdown-lite parser and egui renderer for assistant messages in the Agents stream.
//!
//! Supports headings, paragraphs, bullet/numbered lists, fenced code blocks with one-click
//! copy, inline code, bold/italic, `[label](url)` links, and clickable Petard deep links
//! (`0x...` addresses, `op-NNNN` op ids, and `Rev #N` review revisions).

use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, RichText, Sense, Stroke, Ui,
    Vec2,
};
use std::time::{Duration, Instant};

const CODE_BG: Color32 = Color32::from_rgb(0x0E, 0x11, 0x17);
const CODE_HEADER_BG: Color32 = Color32::from_rgb(0x14, 0x19, 0x23);
const INLINE_CODE_BG: Color32 = Color32::from_rgb(0x1A, 0x1E, 0x28);
const COPY_FLASH: Duration = Duration::from_millis(1400);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkToken {
    Address { raw: String, addr: u64 },
    OpId(String),
    ReviewRev { raw: String, rev: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading { level: u8, text: String },
    Paragraph(String),
    CodeFence { lang: Option<String>, code: String },
    List { ordered: bool, items: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
    Link { label: String, url: String },
    DeepLink(DeepLinkToken),
}

#[derive(Debug, Default)]
pub struct MarkdownOutput {
    pub clicked_links: Vec<DeepLinkToken>,
    pub copied_key: Option<String>,
}

/// Parses a markdown-lite document into top-level blocks.
pub fn parse_blocks(input: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block: ```lang
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.trim();
            let lang = (!lang.is_empty()).then(|| lang.to_string());
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim().starts_with("```") {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::CodeFence {
                lang,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Heading: #, ##, ###
        if let Some((level, text)) = parse_heading(trimmed) {
            blocks.push(Block::Heading {
                level,
                text: text.to_string(),
            });
            i += 1;
            continue;
        }

        // Unordered list: - item or * item
        if parse_unordered_item(trimmed).is_some() {
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some(item) = parse_unordered_item(lines[i].trim()) {
                    items.push(item.to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(Block::List {
                ordered: false,
                items,
            });
            continue;
        }

        // Ordered list: 1. item
        if parse_ordered_item(trimmed).is_some() {
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some(item) = parse_ordered_item(lines[i].trim()) {
                    items.push(item.to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(Block::List {
                ordered: true,
                items,
            });
            continue;
        }

        // Paragraph: join contiguous plain lines until blank line or block opener.
        let mut para = Vec::new();
        while i < lines.len() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with("```")
                || parse_heading(t).is_some()
                || parse_unordered_item(t).is_some()
                || parse_ordered_item(t).is_some()
            {
                break;
            }
            para.push(t);
            i += 1;
        }
        if !para.is_empty() {
            blocks.push(Block::Paragraph(para.join(" ")));
        }
    }

    blocks
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=3).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(text) = rest.strip_prefix(' ') {
            let text = text.trim();
            if !text.is_empty() {
                return Some((hashes as u8, text));
            }
        }
    }
    None
}

fn parse_unordered_item(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_ordered_item(trimmed: &str) -> Option<&str> {
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    trimmed[digits..]
        .strip_prefix(". ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Parses inline markdown (bold, italic, inline code, `[label](url)` links) and detects
/// Petard deep-link tokens (`0x...`, `op-NNNN`, `Rev #N`).
pub fn parse_inlines(input: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(end) = input[i + 1..].find('`') {
                flush_plain(&mut plain, &mut out);
                let inner = &input[i + 1..i + 1 + end];
                if let Some(tok) = exact_deep_link(inner.trim()) {
                    out.push(Inline::DeepLink(tok));
                } else {
                    out.push(Inline::Code(inner.to_string()));
                }
                i = i + 1 + end + 1;
                continue;
            }
        }

        // Bold: **...**
        if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            if let Some(end) = input[i + 2..].find("**") {
                if end > 0 {
                    flush_plain(&mut plain, &mut out);
                    out.push(Inline::Bold(input[i + 2..i + 2 + end].to_string()));
                    i = i + 2 + end + 2;
                    continue;
                }
            }
        }

        // Italic: *...*
        if bytes[i] == b'*' {
            if let Some(end) = input[i + 1..].find('*') {
                if end > 0 && !input[i + 1..i + 1 + end].starts_with(' ') {
                    flush_plain(&mut plain, &mut out);
                    out.push(Inline::Italic(input[i + 1..i + 1 + end].to_string()));
                    i = i + 1 + end + 1;
                    continue;
                }
            }
        }

        // Markdown link: [label](url)
        if bytes[i] == b'[' {
            if let Some((label, url, next_i)) = parse_md_link(input, i) {
                flush_plain(&mut plain, &mut out);
                out.push(Inline::Link {
                    label: label.to_string(),
                    url: url.to_string(),
                });
                i = next_i;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        plain.push(ch);
        i += ch.len_utf8();
    }

    flush_plain(&mut plain, &mut out);
    out
}

fn parse_md_link(input: &str, start: usize) -> Option<(&str, &str, usize)> {
    let rest = &input[start + 1..];
    let close_bracket = rest.find(']')?;
    let label = &rest[..close_bracket];
    if label.is_empty() {
        return None;
    }
    let after_bracket = &rest[close_bracket + 1..];
    let after_paren = after_bracket.strip_prefix('(')?;
    let close_paren = after_paren.find(')')?;
    let url = after_paren[..close_paren].trim();
    if url.is_empty() {
        return None;
    }
    let next_i = start + 1 + close_bracket + 1 + 1 + close_paren + 1;
    Some((label, url, next_i))
}

fn flush_plain(plain: &mut String, out: &mut Vec<Inline>) {
    if plain.is_empty() {
        return;
    }
    let chunk = std::mem::take(plain);
    split_deep_links(&chunk, out);
}

/// Scans a plain text run for `0x...`, `op-NNNN`, and `Rev #N` tokens.
fn split_deep_links(text: &str, out: &mut Vec<Inline>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut run_start = 0;

    while i < bytes.len() {
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
        if boundary_ok {
            if let Some((tok, len)) = match_deep_link_at(&text[i..]) {
                let after = i + len;
                let end_ok = after == bytes.len()
                    || (!bytes[after].is_ascii_alphanumeric() && bytes[after] != b'_');
                if end_ok {
                    if i > run_start {
                        out.push(Inline::Text(text[run_start..i].to_string()));
                    }
                    out.push(Inline::DeepLink(tok));
                    i = after;
                    run_start = after;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    if run_start < text.len() {
        out.push(Inline::Text(text[run_start..].to_string()));
    }
}

pub fn exact_deep_link(s: &str) -> Option<DeepLinkToken> {
    let (tok, len) = match_deep_link_at(s)?;
    (len == s.len()).then_some(tok)
}

fn match_deep_link_at(s: &str) -> Option<(DeepLinkToken, usize)> {
    // Hex address: 0x[0-9a-fA-F]{4,16}
    if s.starts_with("0x") || s.starts_with("0X") {
        let hex_len = s[2..].bytes().take_while(|b| b.is_ascii_hexdigit()).count();
        if (4..=16).contains(&hex_len) {
            let total = 2 + hex_len;
            let raw = s[..total].to_string();
            if let Ok(addr) = u64::from_str_radix(&s[2..total], 16) {
                return Some((DeepLinkToken::Address { raw, addr }, total));
            }
        }
    }

    // Op id: op-[0-9]{1,8}
    if let Some(rest) = s.strip_prefix("op-") {
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if (1..=8).contains(&digits) {
            let total = 3 + digits;
            return Some((DeepLinkToken::OpId(s[..total].to_string()), total));
        }
    }

    // Review revision: Rev #N or rev #N
    if s.starts_with("Rev #") || s.starts_with("rev #") {
        let digits = s[5..].bytes().take_while(|b| b.is_ascii_digit()).count();
        if (1..=6).contains(&digits) {
            let total = 5 + digits;
            if let Ok(rev) = s[5..total].parse::<u32>() {
                return Some((
                    DeepLinkToken::ReviewRev {
                        raw: s[..total].to_string(),
                        rev,
                    },
                    total,
                ));
            }
        }
    }

    None
}

/// Renders markdown-lite text into `ui`, returning any clicked deep links or code-block copy keys.
pub fn render(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    input: &str,
    copied_feedback: Option<&(String, Instant)>,
) -> MarkdownOutput {
    let mut out = MarkdownOutput::default();
    let blocks = parse_blocks(input);
    if blocks.is_empty() {
        return out;
    }

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        for (idx, block) in blocks.iter().enumerate() {
            match block {
                Block::Heading { level, text } => {
                    let size = match level {
                        1 => 15.5,
                        2 => 14.5,
                        _ => 13.5,
                    };
                    ui.add(Label::new(RichText::new(text).color(t.ink).strong().size(size)).wrap());
                }
                Block::Paragraph(text) => {
                    render_inlines(ui, t, text, &mut out);
                }
                Block::List { ordered, items } => {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for (item_idx, item) in items.iter().enumerate() {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let marker = if *ordered {
                                    format!("{}.", item_idx + 1)
                                } else {
                                    "-".to_string()
                                };
                                ui.label(
                                    RichText::new(marker)
                                        .color(t.muted)
                                        .font(FontId::monospace(12.5)),
                                );
                                ui.vertical(|ui| {
                                    render_inlines(ui, t, item, &mut out);
                                });
                            });
                        }
                    });
                }
                Block::CodeFence { lang, code } => {
                    let copy_key = format!("code:{msg_key}:{idx}");
                    let just_copied = copied_feedback
                        .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
                    if render_code_fence(ui, t, lang.as_deref(), code, &copy_key, just_copied) {
                        ui.ctx().copy_text(code.clone());
                        out.copied_key = Some(copy_key);
                    }
                }
            }
        }
    });

    out
}

fn render_inlines(ui: &mut Ui, t: &Tokens, text: &str, out: &mut MarkdownOutput) {
    let inlines = parse_inlines(text);
    // Fast path: single plain text run wraps natively with zero horizontal-wrap fragmentation.
    if inlines.len() == 1 {
        if let Inline::Text(s) = &inlines[0] {
            ui.add(Label::new(RichText::new(s).color(t.ink).size(13.5)).wrap());
            return;
        }
    }

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(3.0, 3.0);
        for tok in inlines {
            match tok {
                Inline::Text(s) => {
                    ui.add(Label::new(RichText::new(s).color(t.ink).size(13.5)).wrap());
                }
                Inline::Bold(s) => {
                    ui.add(Label::new(RichText::new(s).color(t.ink).strong().size(13.5)).wrap());
                }
                Inline::Italic(s) => {
                    ui.add(Label::new(RichText::new(s).color(t.ink).italics().size(13.5)).wrap());
                }
                Inline::Code(s) => {
                    Frame::NONE
                        .fill(INLINE_CODE_BG)
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.label(RichText::new(s).font(FontId::monospace(12.0)).color(t.cyan));
                        });
                }
                Inline::Link { label, url } => {
                    let resp = ui
                        .add(
                            Label::new(RichText::new(label).color(t.cyan).underline().size(13.5))
                                .sense(Sense::click()),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(&url);
                    if resp.clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                    }
                }
                Inline::DeepLink(dl) => {
                    let (label, accent, tip) = match &dl {
                        DeepLinkToken::Address { raw, .. } => {
                            (raw.as_str(), t.cyan, "Inspect address in Memory")
                        }
                        DeepLinkToken::OpId(id) => (id.as_str(), t.purple, "Reveal op in Console"),
                        DeepLinkToken::ReviewRev { raw, .. } => {
                            (raw.as_str(), t.amber, "Open Review revision")
                        }
                    };
                    let resp = Frame::NONE
                        .fill(accent.gamma_multiply(0.14))
                        .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.35)))
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.add(
                                Label::new(
                                    RichText::new(label)
                                        .font(FontId::monospace(12.0))
                                        .color(accent),
                                )
                                .sense(Sense::click()),
                            )
                        })
                        .inner
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(tip);
                    if resp.clicked() {
                        out.clicked_links.push(dl);
                    }
                }
            }
        }
    });
}

fn render_code_fence(
    ui: &mut Ui,
    t: &Tokens,
    lang: Option<&str>,
    code: &str,
    copy_key: &str,
    just_copied: bool,
) -> bool {
    let mut copied = false;
    Frame::NONE
        .fill(CODE_BG)
        .stroke(Stroke::new(1.0_f32, t.border.gamma_multiply(0.75)))
        .corner_radius(CornerRadius::same(6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            // Header strip: language label + Copy button.
            Frame::NONE
                .fill(CODE_HEADER_BG)
                .corner_radius(CornerRadius {
                    nw: 5,
                    ne: 5,
                    sw: 0,
                    se: 0,
                })
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let tag = lang.unwrap_or("text");
                        ui.label(
                            RichText::new(tag)
                                .font(FontId::monospace(11.0))
                                .color(t.muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = if just_copied { "Copied" } else { "Copy" };
                            let color = if just_copied { t.ok } else { t.muted };
                            let btn = ui
                                .add(
                                    egui::Button::new(RichText::new(label).size(11.0).color(color))
                                        .frame(false),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Copy code block");
                            let (icon_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(13.0), Sense::hover());
                            icons::paint_copy_icon(
                                ui.painter(),
                                icon_rect.center(),
                                color,
                                CODE_HEADER_BG,
                            );
                            if btn.clicked() {
                                copied = true;
                            }
                        });
                    });
                });

            egui::ScrollArea::horizontal()
                .id_salt(("md_code", copy_key))
                .show(ui, |ui| {
                    Frame::NONE
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.add(Label::new(
                                RichText::new(code)
                                    .font(FontId::monospace(12.0))
                                    .color(t.ink),
                            ));
                        });
                });
        });
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_paragraphs_lists_and_code_fences() {
        let src = "\
# Root Cause
Buffer overflow at `0x401000` in **main**.

- Check `op-0014`
- Review Rev #3

1. Patch bounds
2. Re-run golden

```c
int sum(int n) { return n; }
```";
        let blocks = parse_blocks(src);
        assert_eq!(blocks.len(), 5);
        assert_eq!(
            blocks[0],
            Block::Heading {
                level: 1,
                text: "Root Cause".into()
            }
        );
        assert_eq!(
            blocks[1],
            Block::Paragraph("Buffer overflow at `0x401000` in **main**.".into())
        );
        assert_eq!(
            blocks[2],
            Block::List {
                ordered: false,
                items: vec!["Check `op-0014`".into(), "Review Rev #3".into()]
            }
        );
        assert_eq!(
            blocks[3],
            Block::List {
                ordered: true,
                items: vec!["Patch bounds".into(), "Re-run golden".into()]
            }
        );
        assert_eq!(
            blocks[4],
            Block::CodeFence {
                lang: Some("c".into()),
                code: "int sum(int n) { return n; }".into()
            }
        );
    }

    #[test]
    fn parses_inlines_and_petard_deep_links() {
        let inlines = parse_inlines(
            "Patched **bounds** near 0x401000 via `op-0014` (*verified*) in Rev #7 and [docs](https://example.com).",
        );
        assert!(inlines.contains(&Inline::Bold("bounds".into())));
        assert!(inlines.contains(&Inline::Italic("verified".into())));
        assert!(inlines.contains(&Inline::DeepLink(DeepLinkToken::Address {
            raw: "0x401000".into(),
            addr: 0x401000,
        })));
        assert!(inlines.contains(&Inline::DeepLink(DeepLinkToken::OpId("op-0014".into()))));
        assert!(
            inlines.contains(&Inline::DeepLink(DeepLinkToken::ReviewRev {
                raw: "Rev #7".into(),
                rev: 7,
            }))
        );
        assert!(inlines.contains(&Inline::Link {
            label: "docs".into(),
            url: "https://example.com".into(),
        }));
    }

    #[test]
    fn headless_render_handles_all_markdown_blocks_without_panic() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let src =
            "## Fix\nUpdated 0x401000 in `op-0009`.\n\n```asm\nnop\nret\n```\n\n- Verified Rev #2";
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(760.0, 500.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let out = render(ui, &t, "m1", src, None);
                assert!(out.clicked_links.is_empty());
            });
        });
    }
}
