// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Cross-tab links out of the Memory tab: the structured Ask Agent prompt that pre-fills the
//! Chat composer, and the IR node a Memory selection reveals.

use super::feed::{format_addr_compact, MemoryModel, MemoryOpItem, MemoryRegionItem};
use super::ledger::hex_preview;

/// Bytes quoted in an Ask Agent prompt.
const ASK_BYTES: usize = 32;

/// What the user is asking the agent about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AskContext {
    pub target_id: Option<String>,
    pub pid: Option<String>,
    pub program: String,
    pub addr: Option<u64>,
    pub len: u64,
    pub region: Option<String>,
    /// Bytes at `addr` as the viewer shows them (`None` = not loaded).
    pub bytes: Vec<Option<u8>>,
    pub op_line: Option<String>,
    pub guard_hits: Vec<String>,
}

impl AskContext {
    /// Context for an address range, with the region holding it.
    pub fn for_range(model: &MemoryModel, addr: u64, len: u64, bytes: Vec<Option<u8>>) -> Self {
        Self {
            target_id: model
                .live
                .as_ref()
                .and_then(|l| l.target_id())
                .map(str::to_string),
            pid: model.active_pid.clone(),
            program: model.active_program.clone(),
            addr: Some(addr),
            len: len.max(1),
            region: region_line(model, addr),
            bytes,
            ..Default::default()
        }
    }

    pub fn with_op(mut self, op: &MemoryOpItem) -> Self {
        let mut line = format!(
            "{} {}",
            op.op_id.as_deref().unwrap_or("op"),
            if op.tool.is_empty() {
                op.kind.short_tag()
            } else {
                op.tool.as_str()
            }
        );
        if let Some(p) = op.prov.as_ref() {
            line.push_str(&format!(" ({}): {}", p.correlation(), p.diff_summary()));
        } else {
            line.push_str(&format!(": {}", op.summary));
        }
        if let Some(r) = op.cited_in_rev {
            line.push_str(&format!(" - cited in Review Rev #{r}"));
        }
        self.op_line = Some(line);
        self
    }

    /// The composer text: a `[Memory]` header block, then an empty question line.
    pub fn prompt(&self) -> String {
        let mut lines = Vec::new();
        let who = match (self.pid.as_deref(), self.target_id.as_deref()) {
            (Some(p), Some(t)) => format!("pid {p} ({t})"),
            (Some(p), None) => format!("pid {p}"),
            (None, Some(t)) => t.to_string(),
            (None, None) => "the target".into(),
        };
        let prog = if self.program.is_empty() {
            String::new()
        } else {
            format!(" {}", self.program)
        };
        lines.push(format!("[Memory] About {who}{prog}"));
        if let Some(a) = self.addr {
            let mut l = format!("Address: {} +{} B", format_addr_compact(a), self.len);
            if let Some(r) = self.region.as_deref() {
                l.push_str(&format!(" in {r}"));
            }
            lines.push(l);
        }
        if !self.bytes.is_empty() {
            let known: Option<Vec<u8>> = self.bytes.iter().take(ASK_BYTES).copied().collect();
            let shown = match known {
                Some(b) => hex_preview(&b),
                None => self
                    .bytes
                    .iter()
                    .take(16)
                    .map(|b| b.map_or("??".to_string(), |v| format!("{v:02x}")))
                    .collect::<Vec<_>>()
                    .join(" "),
            };
            lines.push(format!("Bytes: {shown}"));
        }
        if let Some(op) = self.op_line.as_deref() {
            lines.push(format!("Op: {op}"));
        }
        for g in &self.guard_hits {
            lines.push(format!("Guard: {g}"));
        }
        lines.push(String::new());
        lines.push("Question: ".into());
        lines.join("\n")
    }
}

fn region_line(model: &MemoryModel, addr: u64) -> Option<String> {
    model
        .regions
        .iter()
        .filter(|r| r.start <= addr && addr < r.end)
        .min_by_key(|r| r.size)
        .map(region_label)
}

fn region_label(r: &MemoryRegionItem) -> String {
    let name = if r.path.is_empty() {
        r.group.as_str()
    } else {
        r.path.as_str()
    };
    format!("{name} {}", r.perms).trim().to_string()
}

/// IR node a Memory op reveals: its Patch / AddressRange node, else the region holding it.
pub fn ir_node_for_op(model: &MemoryModel, op: &MemoryOpItem) -> Option<String> {
    op.ir_node_id.clone().or_else(|| {
        let a = op.addr?;
        model
            .regions
            .iter()
            .filter(|r| r.start <= a && a < r.end)
            .min_by_key(|r| r.size)
            .map(|r| r.id.clone())
    })
}

/// IR node for a hex address: the latest agent op covering it (its Patch / AddressRange
/// node), else the smallest region holding it. `model.ops` is newest first (after the
/// pending gate), so the first covering op is the latest.
pub fn ir_node_for_addr(model: &MemoryModel, addr: u64) -> Option<String> {
    model
        .ops
        .iter()
        .filter(|o| o.prov.as_ref().is_some_and(|p| p.covers(addr)))
        .find_map(|o| o.ir_node_id.clone())
        .or_else(|| {
            model
                .regions
                .iter()
                .filter(|r| r.start <= addr && addr < r.end)
                .min_by_key(|r| r.size)
                .map(|r| r.id.clone())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::feed::MemoryOpKind;
    use crate::memory::ledger::{LedgerOp, MemOpDto};
    use std::sync::Arc;

    fn model() -> MemoryModel {
        MemoryModel {
            active_pid: Some("40".into()),
            active_program: "memfixture".into(),
            regions: vec![MemoryRegionItem {
                id: "memory_region:0x404000-0x405000".into(),
                start: 0x404000,
                end: 0x405000,
                size: 0x1000,
                perms: "rw-p".into(),
                path: "/usr/local/bin/memfixture".into(),
                offset: 0,
                group: "memfixture".into(),
                jit_like: false,
                rwx: false,
                read_count: 0,
                write_count: 1,
                bp_count: 0,
            }],
            ..Default::default()
        }
    }

    fn write_op() -> MemoryOpItem {
        let prov = LedgerOp::from_dto(MemOpDto {
            seq: 2,
            op_id: "op-0002".into(),
            kind: "write".into(),
            tool: "write_memory".into(),
            turn_id: Some("turn-001".into()),
            call_id: Some("call-001".into()),
            addr: 0x404000,
            len: 4,
            before_b64: Some("AQAAAA==".into()),
            after_b64: Some("KgAAAA==".into()),
            ..Default::default()
        });
        MemoryOpItem {
            key: "op:op-0002".into(),
            kind: MemoryOpKind::Write,
            op_id: Some("op-0002".into()),
            tool: "write_memory".into(),
            addr: Some(0x404000),
            len: Some(4),
            region_label: String::new(),
            summary: "0x000000404000 +4 B".into(),
            ir_node_id: None,
            cited_in_rev: Some(3),
            prov: Some(Arc::new(prov)),
            target_pid: None,
        }
    }

    #[test]
    fn ask_agent_prompt_carries_address_region_bytes_and_op_provenance() {
        let m = model();
        let ctx =
            AskContext::for_range(&m, 0x404000, 4, vec![Some(0x2a), Some(0), Some(0), Some(0)])
                .with_op(&write_op());
        let text = ctx.prompt();
        assert_eq!(
            text,
            "[Memory] About pid 40 memfixture\n\
             Address: 0x000000404000 +4 B in /usr/local/bin/memfixture rw-p\n\
             Bytes: 2a 00 00 00\n\
             Op: op-0002 write_memory (turn-001 / call-001): 01 00 00 00 -> 2a 00 00 00 - cited in Review Rev #3\n\
             \n\
             Question: "
        );
        assert!(text.is_ascii());
        let partial = AskContext::for_range(&m, 0x500000, 2, vec![Some(1), None]).prompt();
        assert!(partial.contains("Bytes: 01 ??"), "{partial}");
        assert!(
            !partial.contains(" in "),
            "unmapped address names no region: {partial}"
        );
    }

    #[test]
    fn show_in_ir_prefers_the_op_node_then_the_region() {
        let m = model();
        let mut op = write_op();
        assert_eq!(
            ir_node_for_op(&m, &op).as_deref(),
            Some("memory_region:0x404000-0x405000")
        );
        op.ir_node_id = Some("patch:op-0002:0x404000:4:write_memory".into());
        assert_eq!(
            ir_node_for_op(&m, &op).as_deref(),
            Some("patch:op-0002:0x404000:4:write_memory")
        );
        op.ir_node_id = None;
        let mut m2 = model();
        assert_eq!(
            ir_node_for_addr(&m2, 0x404002).as_deref(),
            Some("memory_region:0x404000-0x405000"),
            "no op: the region"
        );
        assert_eq!(
            ir_node_for_addr(&m2, 0x500000),
            None,
            "outside every region"
        );
        let mut linked = write_op();
        linked.ir_node_id = Some("patch:op-0002:0x404000:4:write_memory".into());
        m2.ops.insert(0, linked);
        assert_eq!(
            ir_node_for_addr(&m2, 0x404003).as_deref(),
            Some("patch:op-0002:0x404000:4:write_memory"),
            "the op covering it wins"
        );
        assert_eq!(
            ir_node_for_addr(&m2, 0x404004).as_deref(),
            Some("memory_region:0x404000-0x405000"),
            "past the op's 4 bytes"
        );
        assert_eq!(
            ir_node_for_addr(&m2, 0x405000),
            None,
            "a region's end is exclusive"
        );
        // A newer op over the same bytes wins over the older one; ops are newest first.
        let mut newer = write_op();
        newer.ir_node_id = Some("patch:op-0009:0x404000:4:write_memory".into());
        m2.ops.insert(0, newer);
        assert_eq!(
            ir_node_for_addr(&m2, 0x404001).as_deref(),
            Some("patch:op-0009:0x404000:4:write_memory"),
            "the latest covering op"
        );
        op.addr = Some(0x900000);
        assert!(ir_node_for_op(&m, &op).is_none());
    }
}
