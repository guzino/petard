// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Agent memory op ledger (`/api/memory/ops` plus WS `memory_op`) and the provenance it
//! drives: read and write spans, Mutation Gate ghost bytes, guard ranges, address-keyed
//! tooltips, and historical bytes for post-mortem browsing.

use crate::transport::MemoryPreview;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Ops kept per target, matching the control's ring.
pub const LEDGER_CAP: usize = 10_000;
/// Bytes shown per side in a before -> after summary.
const DIFF_PREVIEW_BYTES: usize = 16;
/// Ops listed in one hex tooltip before "+N more".
const TOOLTIP_OPS: usize = 4;

/// One ledger record as served by `/api/memory/ops` (bytes present) or carried by a WS
/// `memory_op` summary (bytes absent).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct MemOpDto {
    pub seq: u64,
    pub op_id: String,
    pub kind: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(default)]
    pub review_rev: Option<u32>,
    #[serde(default)]
    pub target_id: String,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub write_seq: u64,
    pub addr: u64,
    #[serde(default)]
    pub len: u64,
    #[serde(default)]
    pub total_len: u64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub bytes_b64: Option<String>,
    #[serde(default)]
    pub before_b64: Option<String>,
    #[serde(default)]
    pub after_b64: Option<String>,
    #[serde(default)]
    pub ir_node_id: Option<String>,
    #[serde(default)]
    pub t_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OpsDto {
    #[serde(default)]
    pub ops: Vec<MemOpDto>,
    #[serde(default)]
    pub next_seq: Option<u64>,
}

/// A ledger op with its byte payloads decoded once at ingest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerOp {
    pub dto: MemOpDto,
    /// Bytes read (reads).
    pub bytes: Option<Vec<u8>>,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

impl LedgerOp {
    pub fn from_dto(dto: MemOpDto) -> Self {
        let dec = |s: &Option<String>| s.as_deref().and_then(|b| decode_b64(b).ok());
        Self {
            bytes: dec(&dto.bytes_b64),
            before: dec(&dto.before_b64),
            after: dec(&dto.after_b64),
            dto,
        }
    }

    pub fn is_write(&self) -> bool {
        self.dto.kind == "write"
    }

    #[cfg(test)]
    pub fn has_bytes(&self) -> bool {
        self.bytes.is_some() || self.before.is_some() || self.after.is_some()
    }

    /// Byte length shown on the canvas (never zero).
    pub fn span_len(&self) -> u64 {
        self.dto.len.max(1)
    }

    pub fn covers(&self, addr: u64) -> bool {
        addr >= self.dto.addr && addr - self.dto.addr < self.span_len()
    }

    pub fn overlaps(&self, start: u64, end: u64) -> bool {
        self.dto.addr < end && start < self.dto.addr.saturating_add(self.span_len())
    }

    /// The byte the target held at `addr` right after this op, when the ledger kept it.
    pub fn byte_after(&self, addr: u64) -> Option<u8> {
        if !self.covers(addr) {
            return None;
        }
        let i = (addr - self.dto.addr) as usize;
        let src = if self.is_write() {
            self.after.as_ref()
        } else {
            self.bytes.as_ref()
        };
        src.and_then(|b| b.get(i).copied())
    }

    /// `01 00 00 00 -> 2a 00 00 00` for writes, the read bytes for reads; honors
    /// `truncated` (the ledger keeps at most 4 KiB per op).
    pub fn diff_summary(&self) -> String {
        let total = self.dto.total_len.max(self.dto.len);
        let trunc = if self.dto.truncated {
            format!(" (first {} of {total} B kept)", self.dto.len)
        } else {
            String::new()
        };
        if self.is_write() {
            match (self.before.as_ref(), self.after.as_ref()) {
                (Some(b), Some(a)) => {
                    format!("{} -> {}{trunc}", hex_preview(b), hex_preview(a))
                }
                (None, Some(a)) => format!("?? -> {}{trunc}", hex_preview(a)),
                _ => format!("{total} B written (bytes not kept){trunc}"),
            }
        } else {
            match self.bytes.as_ref() {
                Some(b) => format!("read {}{trunc}", hex_preview(b)),
                None => format!("{total} B read (bytes not kept){trunc}"),
            }
        }
    }

    /// `turn-001 / call-001`, or `external` when the call carried no `_meta`.
    pub fn correlation(&self) -> String {
        match (self.dto.turn_id.as_deref(), self.dto.call_id.as_deref()) {
            (Some(t), Some(c)) => format!("{t} / {c}"),
            (Some(t), None) => t.to_string(),
            (None, Some(c)) => c.to_string(),
            (None, None) if self.dto.actor.is_empty() => "no turn".into(),
            (None, None) => self.dto.actor.clone(),
        }
    }
}

/// Space-separated hex of up to 16 bytes, with `..` when there are more.
pub fn hex_preview(bytes: &[u8]) -> String {
    let mut s = bytes
        .iter()
        .take(DIFF_PREVIEW_BYTES)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    if bytes.len() > DIFF_PREVIEW_BYTES {
        s.push_str(" ..");
    }
    s
}

/// One target's ledger, keyed by `seq`.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    ops: BTreeMap<u64, Arc<LedgerOp>>,
    /// Highest `seq` ingested from an ops page (with bytes); the next incremental fetch
    /// starts after it. WS summaries never advance it, so their bytes are fetched later.
    pub page_seq: u64,
}

impl Ledger {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn ingest_page(&mut self, ops: Vec<MemOpDto>) -> usize {
        let n = ops.len();
        for dto in ops {
            self.page_seq = self.page_seq.max(dto.seq);
            self.ops.insert(dto.seq, Arc::new(LedgerOp::from_dto(dto)));
        }
        self.trim();
        n
    }

    /// Adds a WS summary unless the full record is already here.
    pub fn ingest_summary(&mut self, dto: MemOpDto) -> bool {
        if self.ops.contains_key(&dto.seq) {
            return false;
        }
        self.ops.insert(dto.seq, Arc::new(LedgerOp::from_dto(dto)));
        self.trim();
        true
    }

    fn trim(&mut self) {
        while self.ops.len() > LEDGER_CAP {
            let Some(first) = self.ops.keys().next().copied() else {
                break;
            };
            self.ops.remove(&first);
        }
    }

    pub fn newest_first(&self) -> Vec<Arc<LedgerOp>> {
        self.ops.values().rev().cloned().collect()
    }
}

/// Activity filter for the rail and the drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpFilter {
    #[default]
    All,
    Reads,
    Writes,
    /// Ops inside the region holding the hex cursor.
    Region,
}

impl OpFilter {
    pub const ALL: [(OpFilter, &'static str); 4] = [
        (OpFilter::All, "All"),
        (OpFilter::Reads, "R"),
        (OpFilter::Writes, "W"),
        (OpFilter::Region, "Region"),
    ];

    /// `region` is the `[start, end)` holding the cursor, when known.
    pub fn matches(
        self,
        is_write: Option<bool>,
        addr: Option<u64>,
        region: Option<(u64, u64)>,
    ) -> bool {
        match self {
            OpFilter::All => true,
            OpFilter::Reads => is_write == Some(false),
            OpFilter::Writes => is_write == Some(true),
            OpFilter::Region => match (addr, region) {
                (Some(a), Some((s, e))) => s <= a && a < e,
                _ => false,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    Read,
    Write,
    Guard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlaySpan {
    pub start: u64,
    pub len: u64,
    pub kind: SpanKind,
}

impl OverlaySpan {
    pub fn covers(&self, addr: u64) -> bool {
        addr >= self.start && addr - self.start < self.len.max(1)
    }
}

/// Proposed bytes of a paused `write_memory` gate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GhostWrite {
    pub addr: u64,
    pub proposed: Vec<u8>,
    pub before: Option<Vec<u8>>,
    pub before_error: Option<String>,
    pub truncated: bool,
    pub total_len: usize,
}

impl GhostWrite {
    pub fn from_preview(p: &MemoryPreview) -> Option<Self> {
        let proposed = crate::memory::api::decode_hex(&p.proposed_hex).ok()?;
        if proposed.is_empty() {
            return None;
        }
        Some(Self {
            addr: p.addr,
            before: p
                .before_hex
                .as_deref()
                .and_then(|h| crate::memory::api::decode_hex(h).ok()),
            before_error: p.before_error.clone(),
            truncated: p.is_truncated(),
            total_len: p.len.max(proposed.len()),
            proposed,
        })
    }

    pub fn proposed_at(&self, addr: u64) -> Option<u8> {
        let i = addr.checked_sub(self.addr)?;
        self.proposed.get(usize::try_from(i).ok()?).copied()
    }

    pub fn before_at(&self, addr: u64) -> Option<u8> {
        let i = usize::try_from(addr.checked_sub(self.addr)?).ok()?;
        self.before.as_ref()?.get(i).copied()
    }
}

/// Per-cell provenance marks painted on the hex canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellMarks {
    pub read: bool,
    pub write: bool,
    pub guard: bool,
    /// Proposed byte of a pending gate write at this address.
    pub ghost: Option<u8>,
}

impl CellMarks {
    #[cfg(test)]
    pub fn any(&self) -> bool {
        self.read || self.write || self.guard || self.ghost.is_some()
    }
}

/// Overlays for the visible window, built once per frame.
#[derive(Debug, Clone, Default)]
pub struct Overlays {
    pub spans: Vec<OverlaySpan>,
    pub ghost: Option<GhostWrite>,
}

impl Overlays {
    pub fn marks(&self, addr: u64) -> CellMarks {
        let mut m = CellMarks {
            ghost: self.ghost.as_ref().and_then(|g| g.proposed_at(addr)),
            ..Default::default()
        };
        for s in self.spans.iter().filter(|s| s.covers(addr)) {
            match s.kind {
                SpanKind::Read => m.read = true,
                SpanKind::Write => m.write = true,
                SpanKind::Guard => m.guard = true,
            }
        }
        m
    }
}

/// A memory guard range bound to one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardRange {
    pub id: String,
    pub target_id: String,
    pub addr: u64,
    pub len: u64,
    pub rule: String,
    pub kind: String,
}

impl GuardRange {
    pub fn covers(&self, addr: u64) -> bool {
        addr >= self.addr && addr - self.addr < self.len.max(1)
    }
}

/// Spans of `ops` (`(is_write, addr, len)`) and `guards` that overlap `[start, end)`.
pub fn spans_in(
    ops: impl IntoIterator<Item = (bool, u64, u64)>,
    guards: &[GuardRange],
    target_id: Option<&str>,
    start: u64,
    end: u64,
) -> Vec<OverlaySpan> {
    let overlaps = |a: u64, l: u64| a < end && start < a.saturating_add(l.max(1));
    let mut out: Vec<OverlaySpan> = ops
        .into_iter()
        .filter(|(_, a, l)| overlaps(*a, *l))
        .map(|(w, a, l)| OverlaySpan {
            start: a,
            len: l.max(1),
            kind: if w { SpanKind::Write } else { SpanKind::Read },
        })
        .collect();
    out.extend(
        guards
            .iter()
            .filter(|g| target_id == Some(g.target_id.as_str()) && overlaps(g.addr, g.len))
            .map(|g| OverlaySpan {
                start: g.addr,
                len: g.len.max(1),
                kind: SpanKind::Guard,
            }),
    );
    out
}

/// Tooltip text for `addr`: ledger ops (newest first) with turn/call and before -> after,
/// the pending gate write, and guards. `None` when nothing touches the address.
pub fn provenance_tooltip(
    addr: u64,
    ops: &[Arc<LedgerOp>],
    ghost: Option<&GhostWrite>,
    guards: &[GuardRange],
    target_id: Option<&str>,
) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(g) = ghost.filter(|g| g.proposed_at(addr).is_some()) {
        let proposed = g.proposed_at(addr).unwrap_or(0);
        let was = match (g.before_at(addr), g.before_error.as_deref()) {
            (Some(b), _) => format!("was {b:02x}"),
            (None, Some(e)) => format!("before unreadable: {e}"),
            (None, None) => "before unknown".into(),
        };
        let trunc = if g.truncated {
            format!(
                " (preview of first {} of {} B)",
                g.proposed.len(),
                g.total_len
            )
        } else {
            String::new()
        };
        lines.push(format!(
            "GATE write_memory pending: proposes {proposed:02x} ({was}){trunc}"
        ));
    }
    let touching: Vec<&Arc<LedgerOp>> = ops.iter().filter(|o| o.covers(addr)).collect();
    for op in touching.iter().take(TOOLTIP_OPS) {
        let tag = if op.is_write() { "W" } else { "R" };
        let rev = op
            .dto
            .review_rev
            .map(|r| format!(" - cited in Rev #{r}"))
            .unwrap_or_default();
        lines.push(format!(
            "{tag} {} {} ({}){rev}",
            op.dto.op_id,
            if op.dto.tool.is_empty() {
                op.dto.kind.as_str()
            } else {
                op.dto.tool.as_str()
            },
            op.correlation()
        ));
        lines.push(format!("    {}", op.diff_summary()));
    }
    if touching.len() > TOOLTIP_OPS {
        lines.push(format!("+{} more op(s)", touching.len() - TOOLTIP_OPS));
    }
    for g in guards
        .iter()
        .filter(|g| target_id == Some(g.target_id.as_str()) && g.covers(addr))
    {
        lines.push(format!(
            "GUARD {} ({}, {}) 0x{:x} +{} B - advisory",
            g.id, g.kind, g.rule, g.addr, g.len
        ));
    }
    if lines.is_empty() {
        return None;
    }
    lines.insert(0, crate::memory::feed::format_addr_compact(addr));
    Some(lines.join("\n"))
}

/// Newest byte the ledger kept for `addr` (write after-bytes or read bytes).
pub fn historical_byte(ops: &[Arc<LedgerOp>], addr: u64) -> Option<u8> {
    ops.iter().find_map(|o| o.byte_after(addr))
}

/// Standard base64 (with or without padding).
pub fn decode_b64(s: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a') as u32 + 26),
            b'0'..=b'9' => Some((c - b'0') as u32 + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = s
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
        .collect();
    if clean.len() % 4 == 1 {
        return Err("bad base64 length".into());
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let mut acc = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            acc |= val(*c).ok_or("bad base64 char")? << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(acc as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::api::tests::fixture;

    fn fixture_ops() -> Vec<Arc<LedgerOp>> {
        let dto: OpsDto = serde_json::from_str(&fixture("ops.json")).unwrap();
        let mut l = Ledger::default();
        l.ingest_page(dto.ops);
        l.newest_first()
    }

    #[test]
    fn base64_round_trips_fixture_payloads() {
        assert_eq!(decode_b64("AQAAAA==").unwrap(), vec![1, 0, 0, 0]);
        assert_eq!(decode_b64("KgAAAA").unwrap(), vec![0x2a, 0, 0, 0]);
        assert_eq!(decode_b64("").unwrap(), Vec::<u8>::new());
        assert!(decode_b64("A").is_err());
        assert!(decode_b64("A*==").is_err());
    }

    #[test]
    fn ops_fixture_ingests_newest_first_with_decoded_bytes() {
        let ops = fixture_ops();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].dto.op_id, "op-0002");
        assert!(ops[0].is_write());
        assert_eq!(ops[0].before.as_deref(), Some(&[1u8, 0, 0, 0][..]));
        assert_eq!(ops[0].after.as_deref(), Some(&[0x2au8, 0, 0, 0][..]));
        assert_eq!(ops[0].diff_summary(), "01 00 00 00 -> 2a 00 00 00");
        assert_eq!(ops[1].diff_summary(), "read 01 00 00 00");
        assert_eq!(ops[0].correlation(), "turn-001 / call-001");
        assert_eq!(historical_byte(&ops, 0x404000), Some(0x2a));
        assert_eq!(historical_byte(&ops, 0x404004), None);
    }

    #[test]
    fn ws_summary_never_replaces_a_full_record_and_does_not_advance_page_seq() {
        let mut l = Ledger::default();
        let ws: MemOpDto = serde_json::from_str(&fixture("ws_memory_op.json")).unwrap();
        assert!(l.ingest_summary(ws.clone()));
        assert_eq!(l.page_seq, 0);
        assert!(!l.newest_first()[0].has_bytes());
        let dto: OpsDto = serde_json::from_str(&fixture("ops.json")).unwrap();
        l.ingest_page(dto.ops);
        assert_eq!(l.page_seq, 2);
        assert!(!l.ingest_summary(ws));
        assert!(l.newest_first()[0].has_bytes());
    }

    #[test]
    fn ledger_is_capped_and_drops_oldest() {
        let mut l = Ledger::default();
        let ops = (1..=LEDGER_CAP as u64 + 5)
            .map(|seq| MemOpDto {
                seq,
                op_id: format!("op-{seq}"),
                kind: "read".into(),
                addr: 0x1000,
                len: 1,
                ..Default::default()
            })
            .collect();
        l.ingest_page(ops);
        assert_eq!(l.len(), LEDGER_CAP);
        assert_eq!(l.newest_first().last().unwrap().dto.seq, 6);
    }

    #[test]
    fn truncated_ops_say_how_much_was_kept() {
        let op = LedgerOp::from_dto(MemOpDto {
            seq: 1,
            op_id: "op-9".into(),
            kind: "write".into(),
            addr: 0x2000,
            len: 4096,
            total_len: 6000,
            truncated: true,
            after_b64: Some("qrvM".into()),
            ..Default::default()
        });
        let s = op.diff_summary();
        assert!(s.starts_with("?? -> aa bb cc"), "{s}");
        assert!(s.ends_with("(first 4096 of 6000 B kept)"), "{s}");
        let long = hex_preview(&[0u8; 20]);
        assert!(long.ends_with(" .."));
    }

    #[test]
    fn overlay_marks_read_write_guard_and_ghost_cells() {
        let ops = fixture_ops();
        let guards = vec![GuardRange {
            id: "contract:protect-header".into(),
            target_id: "pid:40".into(),
            addr: 0x404000,
            len: 16,
            rule: "no_agent_write".into(),
            kind: "contract".into(),
        }];
        let spans = spans_in(
            ops.iter().map(|o| (o.is_write(), o.dto.addr, o.dto.len)),
            &guards,
            Some("pid:40"),
            0x404000,
            0x404010,
        );
        let preview = MemoryPreview {
            target: "pid:40".into(),
            addr: 0x404008,
            len: 2,
            proposed_hex: "cafe".into(),
            before_hex: Some("0102".into()),
            ..Default::default()
        };
        let ov = Overlays {
            spans,
            ghost: GhostWrite::from_preview(&preview),
        };
        let m = ov.marks(0x404000);
        assert!(m.read && m.write && m.guard && m.ghost.is_none());
        let g = ov.marks(0x404009);
        assert_eq!(g.ghost, Some(0xfe));
        assert!(g.guard && !g.write);
        assert!(!ov.marks(0x404010).any());

        // A guard on another target never paints here ("past target").
        let other = spans_in(Vec::new(), &guards, Some("pid:41"), 0x404000, 0x404010);
        assert!(other.is_empty());
    }

    #[test]
    fn tooltip_is_keyed_by_address_and_lists_op_turn_call_diff_gate_and_guard() {
        let ops = fixture_ops();
        let guards = vec![GuardRange {
            id: "contract:protect-header".into(),
            target_id: "pid:40".into(),
            addr: 0x404000,
            len: 16,
            rule: "no_agent_write".into(),
            kind: "contract".into(),
        }];
        let ghost = GhostWrite::from_preview(&MemoryPreview {
            addr: 0x404000,
            len: 5000,
            proposed_hex: "ff".into(),
            before_error: Some("running".into()),
            truncated: Some(true),
            ..Default::default()
        })
        .unwrap();
        let tip =
            provenance_tooltip(0x404001, &ops, Some(&ghost), &guards, Some("pid:40")).unwrap();
        assert!(tip.starts_with("0x000000404001"), "{tip}");
        assert!(
            tip.contains("W op-0002 write_memory (turn-001 / call-001)"),
            "{tip}"
        );
        assert!(tip.contains("01 00 00 00 -> 2a 00 00 00"), "{tip}");
        assert!(tip.contains("R op-0001 read_memory"), "{tip}");
        assert!(tip.contains("GUARD contract:protect-header"), "{tip}");
        assert!(
            !tip.contains("GATE"),
            "ghost covers only its proposed bytes: {tip}"
        );
        let tip0 =
            provenance_tooltip(0x404000, &ops, Some(&ghost), &guards, Some("pid:40")).unwrap();
        assert!(
            tip0.contains("proposes ff (before unreadable: running)"),
            "{tip0}"
        );
        assert!(tip0.contains("preview of first 1 of 5000 B"), "{tip0}");
        assert!(provenance_tooltip(0x500000, &ops, None, &guards, Some("pid:40")).is_none());
    }

    #[test]
    fn op_filter_matches_kind_and_region() {
        assert!(OpFilter::All.matches(None, None, None));
        assert!(OpFilter::Reads.matches(Some(false), Some(1), None));
        assert!(!OpFilter::Reads.matches(Some(true), Some(1), None));
        assert!(OpFilter::Writes.matches(Some(true), Some(1), None));
        assert!(OpFilter::Region.matches(Some(true), Some(0x10), Some((0, 0x20))));
        assert!(!OpFilter::Region.matches(Some(true), Some(0x30), Some((0, 0x20))));
        assert!(!OpFilter::Region.matches(Some(true), Some(0x10), None));
    }
}
