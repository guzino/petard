// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Go-to parsing, quick anchors, pointer chase, and Back/Forward navigation history.

use super::feed::{format_addr_compact, MemoryRegionItem};
use std::collections::BTreeMap;

pub const HISTORY_CAP: usize = 128;
pub const RECENT_CAP: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GotoTarget {
    Addr(u64),
    /// Register or expression for `/api/memory/eval` (`$rsp`, `*(u64)($rbp - 8)`).
    Expr(String),
    /// Region name or path fragment (`[heap]`, `libc`).
    Search(String),
}

/// Classifies go-to input. Plain hex (with or without `0x`) jumps directly; anything with a
/// register, deref, or arithmetic goes through eval; other words search region names.
pub fn parse_goto(raw: &str) -> Option<GotoTarget> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let digits = lower.strip_prefix("0x").unwrap_or(&lower).replace('_', "");
    let looks_hex = lower.starts_with("0x")
        || (digits.len() >= 4 && digits.chars().any(|c| c.is_ascii_digit()));
    if looks_hex && !digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit()) {
        if let Ok(v) = u64::from_str_radix(&digits, 16) {
            return Some(GotoTarget::Addr(v));
        }
    }
    let arithmetic =
        s.contains(['+', '-', '(']) && s.starts_with(|c: char| c.is_ascii_digit() || c == '(');
    if s.contains('$') || s.starts_with('*') || arithmetic {
        return Some(GotoTarget::Expr(s.to_string()));
    }
    Some(GotoTarget::Search(s.to_string()))
}

/// Human-readable location caption for `addr` against `regions` (shown under the Go-to bar).
/// Returns `(caption, is_unmapped)`.
pub fn location_caption(regions: &[MemoryRegionItem], addr: u64) -> (String, bool) {
    match find_region(regions, addr) {
        Some(r) => (
            format!("{} in {} {}", format_addr_compact(addr), r.group, r.perms),
            false,
        ),
        None => (
            format!("{} is not in any mapped region", format_addr_compact(addr)),
            true,
        ),
    }
}

pub fn find_region(regions: &[MemoryRegionItem], addr: u64) -> Option<&MemoryRegionItem> {
    regions
        .iter()
        .filter(|r| r.start <= addr && addr < r.end)
        .min_by_key(|r| r.size)
}

pub fn search_region<'a>(
    regions: &'a [MemoryRegionItem],
    needle: &str,
) -> Option<&'a MemoryRegionItem> {
    let n = needle.to_ascii_lowercase();
    regions
        .iter()
        .find(|r| r.group.eq_ignore_ascii_case(&n) || r.path.eq_ignore_ascii_case(&n))
        .or_else(|| {
            regions.iter().find(|r| {
                r.group.to_ascii_lowercase().contains(&n)
                    || r.path.to_ascii_lowercase().contains(&n)
            })
        })
}

/// Back/Forward stacks of addresses. A jump to the current address is a no-op, so pointer
/// chains that loop (`p = &p`) never grow history.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NavHistory {
    back: Vec<u64>,
    fwd: Vec<u64>,
}

impl NavHistory {
    /// Records leaving `from` for `to`. Returns `false` when nothing was recorded.
    pub fn visit(&mut self, from: Option<u64>, to: u64) -> bool {
        let Some(from) = from else {
            return false;
        };
        if from == to {
            return false;
        }
        if self.back.last() != Some(&from) {
            self.back.push(from);
            if self.back.len() > HISTORY_CAP {
                self.back.remove(0);
            }
        }
        self.fwd.clear();
        true
    }

    pub fn go_back(&mut self, current: u64) -> Option<u64> {
        while let Some(prev) = self.back.pop() {
            if prev != current {
                self.fwd.push(current);
                return Some(prev);
            }
        }
        None
    }

    pub fn go_forward(&mut self, current: u64) -> Option<u64> {
        while let Some(next) = self.fwd.pop() {
            if next != current {
                self.back.push(current);
                return Some(next);
            }
        }
        None
    }

    pub fn depth(&self) -> (usize, usize) {
        (self.back.len(), self.fwd.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chase {
    Jump(u64),
    Null,
    /// The value is not inside any mapped region.
    NoRegion(u64),
    /// The pointer bytes are not loaded or not readable.
    Unreadable,
    /// The pointer points at its own slot.
    SelfLoop,
}

pub fn read_u64(bytes: &[u8], big_endian: bool) -> Option<u64> {
    let arr: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    Some(if big_endian {
        u64::from_be_bytes(arr)
    } else {
        u64::from_le_bytes(arr)
    })
}

pub fn chase_target(slot: u64, value: Option<u64>, regions: &[MemoryRegionItem]) -> Chase {
    match value {
        None => Chase::Unreadable,
        Some(0) => Chase::Null,
        Some(v) if v == slot => Chase::SelfLoop,
        Some(v) if find_region(regions, v).is_some() => Chase::Jump(v),
        Some(v) => Chase::NoRegion(v),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAnchor {
    pub label: &'static str,
    pub addr: Option<u64>,
    pub hint: String,
}

/// `$rip`, `$rsp`, `$rbp`, stack, heap, and code anchors from registers and maps.
pub fn quick_anchors(
    regs: Option<&BTreeMap<String, u64>>,
    regions: &[MemoryRegionItem],
) -> Vec<QuickAnchor> {
    let reg = |name: &str| regs.and_then(|r| r.get(name).copied());
    let group_start = |key: &str| regions.iter().find(|r| r.group == key).map(|r| r.start);
    let code = reg("rip")
        .and_then(|rip| find_region(regions, rip).map(|r| r.start))
        .or_else(|| {
            regions
                .iter()
                .find(|r| r.perms.contains('x'))
                .map(|r| r.start)
        });
    let stack = reg("rsp")
        .filter(|rsp| find_region(regions, *rsp).is_some())
        .or_else(|| group_start("[stack]"));
    let reg_hint = |name: &str| match reg(name) {
        Some(v) => format!("{name} = 0x{v:x}"),
        None => format!("{name}: registers load when the target is stopped"),
    };
    vec![
        QuickAnchor {
            label: "$rip",
            addr: reg("rip"),
            hint: reg_hint("rip"),
        },
        QuickAnchor {
            label: "$rsp",
            addr: reg("rsp"),
            hint: reg_hint("rsp"),
        },
        QuickAnchor {
            label: "$rbp",
            addr: reg("rbp"),
            hint: reg_hint("rbp"),
        },
        QuickAnchor {
            label: "stack",
            addr: stack,
            hint: "Stack at $rsp (or the [stack] mapping)".into(),
        },
        QuickAnchor {
            label: "heap",
            addr: group_start("[heap]"),
            hint: "Start of the [heap] mapping".into(),
        },
        QuickAnchor {
            label: "code",
            addr: code,
            hint: "Code mapping containing $rip".into(),
        },
    ]
}

/// Most-recent-first list without duplicates.
pub fn push_recent(recent: &mut Vec<u64>, addr: u64) {
    recent.retain(|a| *a != addr);
    recent.insert(0, addr);
    recent.truncate(RECENT_CAP);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(start: u64, end: u64, group: &str, perms: &str) -> MemoryRegionItem {
        MemoryRegionItem {
            id: format!("r{start:x}"),
            start,
            end,
            size: end - start,
            perms: perms.into(),
            path: group.into(),
            offset: 0,
            group: group.into(),
            jit_like: false,
            rwx: false,
            read_count: 0,
            write_count: 0,
            bp_count: 0,
        }
    }

    #[test]
    fn goto_parsing_distinguishes_hex_expr_and_search() {
        assert_eq!(parse_goto(" 0x401000 "), Some(GotoTarget::Addr(0x401000)));
        assert_eq!(
            parse_goto("7fff_ffff_f000"),
            Some(GotoTarget::Addr(0x7fff_ffff_f000))
        );
        assert_eq!(parse_goto("$rsp"), Some(GotoTarget::Expr("$rsp".into())));
        assert_eq!(
            parse_goto("*(u64)($rbp - 8)"),
            Some(GotoTarget::Expr("*(u64)($rbp - 8)".into()))
        );
        assert_eq!(
            parse_goto("[heap]"),
            Some(GotoTarget::Search("[heap]".into()))
        );
        assert_eq!(parse_goto("libc"), Some(GotoTarget::Search("libc".into())));
        assert_eq!(parse_goto("dead"), Some(GotoTarget::Search("dead".into())));
        assert_eq!(parse_goto("   "), None);
    }

    #[test]
    fn history_back_forward_and_self_loop_is_a_no_op() {
        let mut h = NavHistory::default();
        assert!(h.visit(Some(0x1000), 0x2000));
        assert!(h.visit(Some(0x2000), 0x3000));
        assert!(!h.visit(Some(0x3000), 0x3000), "self-loop records nothing");
        for _ in 0..1000 {
            h.visit(Some(0x3000), 0x3000);
        }
        assert_eq!(h.depth(), (2, 0));
        assert_eq!(h.go_back(0x3000), Some(0x2000));
        assert_eq!(h.go_back(0x2000), Some(0x1000));
        assert_eq!(h.go_back(0x1000), None);
        assert_eq!(h.go_forward(0x1000), Some(0x2000));
        assert!(h.visit(Some(0x2000), 0x9000));
        assert_eq!(h.go_forward(0x9000), None, "a new jump clears forward");
    }

    #[test]
    fn history_is_bounded_and_skips_entries_equal_to_current() {
        let mut h = NavHistory::default();
        for i in 0..500u64 {
            h.visit(Some(i), i + 1);
        }
        assert_eq!(h.depth().0, HISTORY_CAP);
        let mut h = NavHistory::default();
        h.visit(Some(0x10), 0x20);
        h.visit(Some(0x20), 0x10);
        assert_eq!(h.go_back(0x10), Some(0x20));
    }

    #[test]
    fn pointer_chase_classifies_targets() {
        let regions = vec![region(0x1000, 0x3000, "[heap]", "rw-p")];
        let le = 0x1010u64.to_le_bytes();
        assert_eq!(read_u64(&le, false), Some(0x1010));
        assert_eq!(read_u64(&le[..4], false), None);
        assert_eq!(
            chase_target(0x1000, Some(0x1010), &regions),
            Chase::Jump(0x1010)
        );
        assert_eq!(chase_target(0x1000, Some(0), &regions), Chase::Null);
        assert_eq!(
            chase_target(0x1000, Some(0x1000), &regions),
            Chase::SelfLoop
        );
        assert_eq!(
            chase_target(0x1000, Some(0x9999), &regions),
            Chase::NoRegion(0x9999)
        );
        assert_eq!(chase_target(0x1000, None, &regions), Chase::Unreadable);
    }

    #[test]
    fn quick_anchors_resolve_from_registers_and_maps() {
        let regions = vec![
            region(0x400000, 0x401000, "memfixture", "r-xp"),
            region(0x1d8e000, 0x1daf000, "[heap]", "rw-p"),
            region(0x7ffd_0000_0000, 0x7ffd_0002_0000, "[stack]", "rw-p"),
        ];
        let none = quick_anchors(None, &regions);
        assert_eq!(none[0].addr, None);
        assert_eq!(none[3].addr, Some(0x7ffd_0000_0000));
        assert_eq!(none[4].addr, Some(0x1d8e000));
        assert_eq!(none[5].addr, Some(0x400000));
        let mut regs = BTreeMap::new();
        regs.insert("rip".to_string(), 0x400123);
        regs.insert("rsp".to_string(), 0x7ffd_0001_0000);
        let a = quick_anchors(Some(&regs), &regions);
        assert_eq!(a[0].addr, Some(0x400123));
        assert_eq!(a[3].addr, Some(0x7ffd_0001_0000));
        assert_eq!(a[5].addr, Some(0x400000));
    }

    #[test]
    fn recent_list_is_mru_and_bounded() {
        let mut r = Vec::new();
        for a in 0..20u64 {
            push_recent(&mut r, a);
        }
        push_recent(&mut r, 15);
        assert_eq!(r.len(), RECENT_CAP);
        assert_eq!(r[0], 15);
        assert_eq!(r.iter().filter(|a| **a == 15).count(), 1);
    }
}
