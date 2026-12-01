// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Value inspector: registers strip, stack lens, and typed decode at the hex cursor.

use super::anchors::find_region;
use super::feed::MemoryRegionItem;
use super::layout::MemoryLayoutReport;
use super::live::RegsState;
use crate::chat::palette;
use crate::shell;
use crate::theme::Tokens;
use eframe::egui::{self, CursorIcon, Rect, RichText, Sense, Ui, Vec2};
use std::collections::{BTreeMap, BTreeSet};

/// General-purpose registers in display order (flags last).
pub const REG_ORDER: &[&str] = &[
    "rip", "rsp", "rbp", "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12",
    "r13", "r14", "r15", "eflags",
];

/// Typed scalars at the cursor; each entry needs that many readable bytes.
pub fn decode_scalars(bytes: &[u8], big_endian: bool) -> Vec<(&'static str, String)> {
    fn take<const N: usize>(b: &[u8], be: bool) -> Option<[u8; N]> {
        let mut a: [u8; N] = b.get(..N)?.try_into().ok()?;
        if be != cfg!(target_endian = "big") {
            a.reverse();
        }
        Some(a)
    }
    let mut out = Vec::new();
    if let Some(a) = take::<1>(bytes, big_endian) {
        out.push(("u8", u8::from_ne_bytes(a).to_string()));
        out.push(("i8", i8::from_ne_bytes(a).to_string()));
    }
    if let Some(a) = take::<2>(bytes, big_endian) {
        out.push(("u16", u16::from_ne_bytes(a).to_string()));
        out.push(("i16", i16::from_ne_bytes(a).to_string()));
    }
    if let Some(a) = take::<4>(bytes, big_endian) {
        out.push(("u32", u32::from_ne_bytes(a).to_string()));
        out.push(("i32", i32::from_ne_bytes(a).to_string()));
        out.push(("f32", format_float(f32::from_ne_bytes(a) as f64)));
    }
    if let Some(a) = take::<8>(bytes, big_endian) {
        out.push(("u64", u64::from_ne_bytes(a).to_string()));
        out.push(("i64", i64::from_ne_bytes(a).to_string()));
        out.push(("f64", format_float(f64::from_ne_bytes(a))));
    }
    out
}

fn format_float(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v.is_infinite() {
        if v > 0.0 { "inf" } else { "-inf" }.into()
    } else if v != 0.0 && (v.abs() >= 1e9 || v.abs() < 1e-4) {
        format!("{v:e}")
    } else {
        format!("{v}")
    }
}

/// Printable ASCII with `.` for everything else.
pub fn ascii_preview(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| {
            if (0x20..0x7f).contains(b) {
                *b as char
            } else {
                '.'
            }
        })
        .collect()
}

/// UTF-8 text up to the first NUL; invalid sequences and controls render as `.`.
pub fn utf8_preview(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end])
        .chars()
        .map(|c| {
            if c.is_control() || c == '\u{fffd}' {
                '.'
            } else {
                c
            }
        })
        .collect()
}

/// Where a pointer-sized value lands, e.g. `[heap] rw-p +0x10`.
pub fn pointer_hint(value: u64, regions: &[MemoryRegionItem]) -> Option<String> {
    let r = find_region(regions, value)?;
    Some(format!("{} {} +0x{:x}", r.group, r.perms, value - r.start))
}

/// Registers that differ from the previous epoch's snapshot.
pub fn changed_regs(regs: &RegsState) -> BTreeSet<String> {
    if regs.prev.is_empty() {
        return BTreeSet::new();
    }
    regs.regs
        .iter()
        .filter(|(k, v)| regs.prev.get(*k) != Some(v))
        .map(|(k, _)| k.clone())
        .collect()
}

/// Ordered `(name, value)` for the strip, general-purpose first.
pub fn ordered_regs(regs: &BTreeMap<String, u64>) -> Vec<(&str, u64)> {
    REG_ORDER
        .iter()
        .filter_map(|n| regs.get(*n).map(|v| (*n, *v)))
        .collect()
}

/// Stack slot addresses from `rsp - 2*8` up through `rsp + after*8`, 8-byte aligned.
pub fn stack_slots(rsp: u64, after: usize) -> Vec<u64> {
    let base = (rsp & !7).saturating_sub(16);
    (0..(after + 2) as u64).map(|i| base + i * 8).collect()
}

/// One stack lens row label: offset from `rsp`, plus `rsp`/`rbp` markers.
pub fn slot_label(slot: u64, rsp: u64, rbp: Option<u64>) -> String {
    let off = slot as i128 - rsp as i128;
    let mut s = if off >= 0 {
        format!("rsp+0x{off:x}")
    } else {
        format!("rsp-0x{:x}", -off)
    };
    if slot == rsp & !7 {
        s.push_str(" <rsp");
    }
    if rbp.is_some_and(|b| b & !7 == slot) {
        s.push_str(" <rbp");
    }
    s
}

/// Height of a list chip (register / stack rows, status badges).
pub const CHIP_H: f32 = 18.0;

/// Fixed-width, non-wrapping list chip in the chat chip language (`CONTROL_BG` rest,
/// `CONTROL_HOVER_BG` hover, chip radius); returns the response.
pub fn chip(
    ui: &mut Ui,
    _t: &Tokens,
    text: &str,
    color: egui::Color32,
    width: f32,
) -> egui::Response {
    let font = egui::FontId::monospace(10.5);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, CHIP_H), Sense::click());
    if ui.is_rect_visible(rect) {
        let bg = if resp.hovered() {
            shell::CONTROL_HOVER_BG
        } else {
            shell::CONTROL_BG
        };
        ui.painter().rect_filled(rect, palette::R_CHIP, bg);
        ui.painter().with_clip_rect(rect.shrink(1.0)).text(
            rect.left_center() + Vec2::new(5.0, 0.0),
            egui::Align2::LEFT_CENTER,
            text,
            font,
            color,
        );
    }
    resp
}

/// Fixed-width toolbar pill at `CONTROL_HEIGHT`: `CONTROL_BG` + the 1 pt kit border (lighter
/// on hover), so toolbar toggles and anchors match the chat buttons.
pub fn control_chip(
    ui: &mut Ui,
    _t: &Tokens,
    text: &str,
    color: egui::Color32,
    width: f32,
) -> egui::Response {
    let font = egui::FontId::monospace(11.0);
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(width, shell::CONTROL_HEIGHT), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let bg = if hovered {
            shell::CONTROL_HOVER_BG
        } else {
            shell::CONTROL_BG
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(shell::CONTROL_RADIUS), bg);
        shell::paint_control_border(ui, rect, hovered, resp.has_focus());
        ui.painter().with_clip_rect(rect.shrink(1.0)).text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            font,
            color,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Register chips laid out in fixed-width columns; returns a clicked register's value.
pub fn draw_registers(
    ui: &mut Ui,
    t: &Tokens,
    regs: &RegsState,
    width: f32,
    col: &'static str,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) -> Option<u64> {
    let changed = changed_regs(regs);
    let chip_w = 168.0_f32.min(width);
    let per_row = ((width + 4.0) / (chip_w + 4.0)).floor().max(1.0) as usize;
    let mut jump = None;
    for row in ordered_regs(&regs.regs).chunks(per_row) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (name, v) in row {
                let hot = changed.contains(*name);
                let text = format!("{name:<6} {v:016x}");
                let resp = chip(ui, t, &text, if hot { t.amber } else { t.ink }, chip_w);
                report.record(col, col_rect, resp.rect);
                let tip = if hot {
                    let old = regs.prev.get(*name).copied().unwrap_or(0);
                    format!("{name} = 0x{v:x} (changed from 0x{old:x}); click to jump")
                } else {
                    format!("{name} = 0x{v:x}; click to jump")
                };
                if resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(tip)
                    .clicked()
                {
                    jump = Some(*v);
                }
            }
        });
    }
    jump
}

pub fn section_label(
    ui: &mut Ui,
    t: &Tokens,
    text: &str,
    col: &'static str,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    let r =
        ui.add(egui::Label::new(RichText::new(text).strong().size(10.5).color(t.muted)).truncate());
    report.record(col, col_rect, r.rect);
}

/// One `label  value` line that truncates instead of wrapping.
pub fn kv_line(
    ui: &mut Ui,
    key: &str,
    value: &str,
    color: egui::Color32,
    col: &'static str,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) -> egui::Response {
    let r = ui.add(
        egui::Label::new(
            RichText::new(format!("{key:<4} {value}"))
                .monospace()
                .size(11.0)
                .color(color),
        )
        .truncate(),
    );
    report.record(col, col_rect, r.rect);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_decode_le_and_be() {
        let b = [0x78, 0x56, 0x34, 0x12, 0x00, 0x00, 0x80, 0x3f];
        let le: BTreeMap<_, _> = decode_scalars(&b, false).into_iter().collect();
        assert_eq!(le["u8"], "120");
        assert_eq!(le["u16"], "22136");
        assert_eq!(le["u32"], "305419896");
        assert_eq!(le["u64"], (0x3f80_0000_1234_5678u64).to_string());
        let be: BTreeMap<_, _> = decode_scalars(&b, true).into_iter().collect();
        assert_eq!(be["u16"], "30806");
        assert_eq!(be["u32"], (0x7856_3412u32).to_string());
        let f = [0x00, 0x00, 0x80, 0x3f];
        let le: BTreeMap<_, _> = decode_scalars(&f, false).into_iter().collect();
        assert_eq!(le["f32"], "1");
        assert!(!le.contains_key("u64"), "short reads only decode what fits");
        let neg = [0xff; 8];
        let le: BTreeMap<_, _> = decode_scalars(&neg, false).into_iter().collect();
        assert_eq!((le["i8"].as_str(), le["i64"].as_str()), ("-1", "-1"));
        assert_eq!(le["f64"], "NaN");
    }

    #[test]
    fn previews_and_pointer_hints() {
        assert_eq!(ascii_preview(b"hi\x00\x7f!"), "hi..!");
        assert_eq!(utf8_preview("h\u{e9}\0zz".as_bytes()), "h\u{e9}");
        assert_eq!(utf8_preview(&[0xff, b'a']), ".a");
        let regions = vec![MemoryRegionItem {
            id: "r".into(),
            start: 0x1000,
            end: 0x2000,
            size: 0x1000,
            perms: "rw-p".into(),
            path: "[heap]".into(),
            offset: 0,
            group: "[heap]".into(),
            jit_like: false,
            rwx: false,
            read_count: 0,
            write_count: 0,
            bp_count: 0,
        }];
        assert_eq!(
            pointer_hint(0x1010, &regions).as_deref(),
            Some("[heap] rw-p +0x10")
        );
        assert_eq!(pointer_hint(0x10, &regions), None);
    }

    #[test]
    fn changed_registers_and_stack_slots() {
        let mut r = RegsState::default();
        r.regs.insert("rip".into(), 2);
        r.regs.insert("rsp".into(), 0x100);
        assert!(
            changed_regs(&r).is_empty(),
            "first epoch has nothing to compare"
        );
        r.prev.insert("rip".into(), 1);
        r.prev.insert("rsp".into(), 0x100);
        assert_eq!(
            changed_regs(&r).into_iter().collect::<Vec<_>>(),
            vec!["rip".to_string()]
        );
        assert_eq!(ordered_regs(&r.regs)[0].0, "rip");

        let slots = stack_slots(0x7ffc_0000_1004, 3);
        assert_eq!(slots[0], 0x7ffc_0000_0ff0);
        assert_eq!(slots.len(), 5);
        assert_eq!(
            slot_label(0x7ffc_0000_1000, 0x7ffc_0000_1000, Some(0x7ffc_0000_1000)),
            "rsp+0x0 <rsp <rbp"
        );
        assert_eq!(
            slot_label(0x7ffc_0000_0ff8, 0x7ffc_0000_1000, None),
            "rsp-0x8"
        );
    }
}
