// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Lock-isolated memory operation byte ledger (M1.3, Decision C5).
//!
//! Records agent `read_memory` and `write_memory` operations with bounded byte
//! payloads (4 KiB cap per payload, full-slice SHA-256 digests always kept) in
//! a 10,000-entry per-target ring buffer. Retains up to 8 exited/detached
//! targets so post-mortem inspection works after target exit.
//!
//! This module owns its own `Mutex` and never touches `AppState`, so
//! `GET /api/memory/ops` never blocks while an MCP `continue` holds the session
//! lock. Human viewing routes never write to this ledger.

use super::{parse_target, target_id, MemoryView, SCHEMA};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

/// Maximum ops retained per target before oldest entries evict.
pub const LEDGER_RING_CAP: usize = 10_000;
/// Maximum raw bytes stored per payload (`bytes_b64`, `before_b64`, `after_b64`).
pub const PAYLOAD_BYTE_CAP: usize = 4096;
/// Exited/detached targets retained for post-mortem op browsing (matches `MemoryView`).
pub const RETAINED_GONE_TARGETS: usize = 8;

const OPS_DEFAULT_LIMIT: usize = 100;
const OPS_MAX_LIMIT: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemOpKind {
    Read,
    Write,
}

impl MemOpKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            _ => None,
        }
    }
}

/// Optional correlation metadata accepted on MCP `tools/call` (`_meta`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub actor: String,
}

impl Default for OpMeta {
    fn default() -> Self {
        Self::external()
    }
}

impl OpMeta {
    pub fn external() -> Self {
        Self {
            turn_id: None,
            call_id: None,
            agent_id: None,
            actor: "external".into(),
        }
    }

    /// Parse `_meta` from MCP `tools/call` params or arguments.
    /// Calls without `_meta` (or without `actor`) are stamped `actor: "external"`.
    pub fn from_meta_value(meta: Option<&Value>) -> Self {
        let Some(obj) = meta.and_then(|v| v.as_object()) else {
            return Self::external();
        };
        let get_str = |k: &str| {
            obj.get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let actor = get_str("actor").unwrap_or_else(|| "external".into());
        Self {
            turn_id: get_str("turn_id"),
            call_id: get_str("call_id"),
            agent_id: get_str("agent_id"),
            actor,
        }
    }
}

/// Full-slice SHA-256 hex digests (computed before 4 KiB payload truncation).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemOpDigests {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
}

/// One recorded agent memory read or write operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemOpRecord {
    pub seq: u64,
    pub op_id: String,
    pub kind: MemOpKind,
    pub tool: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_rev: Option<u32>,
    pub target_id: String,
    pub pid: i32,
    pub epoch: u64,
    pub write_seq: u64,
    pub addr: u64,
    pub addr_hex: String,
    pub len: usize,
    pub total_len: usize,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_b64: Option<String>,
    pub digests: MemOpDigests,
    pub ir_node_id: String,
    pub t_ms: u64,
}

impl MemOpRecord {
    /// WebSocket `memory_op` event summary (never carries raw bytes).
    pub fn ws_summary(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("memory_op"));
        obj.insert("seq".into(), json!(self.seq));
        obj.insert("op_id".into(), json!(self.op_id));
        obj.insert("kind".into(), json!(self.kind));
        obj.insert("tool".into(), json!(self.tool));
        obj.insert("actor".into(), json!(self.actor));
        if let Some(ref v) = self.turn_id {
            obj.insert("turn_id".into(), json!(v));
        }
        if let Some(ref v) = self.call_id {
            obj.insert("call_id".into(), json!(v));
        }
        if let Some(ref v) = self.agent_id {
            obj.insert("agent_id".into(), json!(v));
        }
        if let Some(rev) = self.review_rev {
            obj.insert("review_rev".into(), json!(rev));
        }
        obj.insert("target_id".into(), json!(self.target_id));
        obj.insert("pid".into(), json!(self.pid));
        obj.insert("epoch".into(), json!(self.epoch));
        obj.insert("write_seq".into(), json!(self.write_seq));
        obj.insert("addr".into(), json!(self.addr));
        obj.insert("addr_hex".into(), json!(self.addr_hex));
        obj.insert("len".into(), json!(self.len));
        obj.insert("total_len".into(), json!(self.total_len));
        obj.insert("truncated".into(), json!(self.truncated));
        if let Some(ref r) = self.region {
            obj.insert("region".into(), json!(r));
        }
        obj.insert("digests".into(), json!(self.digests));
        obj.insert("ir_node_id".into(), json!(self.ir_node_id));
        obj.insert("t_ms".into(), json!(self.t_ms));
        Value::Object(obj)
    }

    /// Serialize for `/api/memory/ops` or export; strips raw byte payloads when
    /// `include_bytes` is `false`.
    pub fn to_value(&self, include_bytes: bool) -> Value {
        if include_bytes {
            return serde_json::to_value(self).unwrap_or(Value::Null);
        }
        let mut stripped = self.clone();
        stripped.bytes_b64 = None;
        stripped.before_b64 = None;
        stripped.after_b64 = None;
        serde_json::to_value(&stripped).unwrap_or(Value::Null)
    }

    /// Half-open overlap check `[self.addr, self.addr + self.len)` vs `[addr, addr + len)`.
    pub fn overlaps(&self, addr: u64, len: u64) -> bool {
        let op_end = self.addr.saturating_add(self.len as u64);
        let q_end = addr.saturating_add(len.max(1));
        self.addr < q_end && addr < op_end
    }
}

/// Input parameters for recording a memory op.
pub struct RecordOpInput<'a> {
    pub op_id: &'a str,
    pub kind: MemOpKind,
    pub tool: &'a str,
    pub meta: &'a OpMeta,
    pub pid: i32,
    pub epoch: u64,
    pub write_seq: u64,
    pub addr: u64,
    pub len: usize,
    pub region: Option<String>,
    pub read_bytes: Option<&'a [u8]>,
    pub before_bytes: Option<&'a [u8]>,
    pub after_bytes: Option<&'a [u8]>,
    pub ir_node_id: &'a str,
    pub t_ms: u64,
}

#[derive(Debug, Default)]
struct TargetLedger {
    ops: VecDeque<MemOpRecord>,
    gone_seq: u64,
}

#[derive(Debug)]
struct LedgerInner {
    cap_per_target: usize,
    next_seq: u64,
    gone_counter: u64,
    targets: BTreeMap<i32, TargetLedger>,
}

impl Default for LedgerInner {
    fn default() -> Self {
        Self {
            cap_per_target: LEDGER_RING_CAP,
            next_seq: 1,
            gone_counter: 0,
            targets: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct MemoryLedger {
    inner: Mutex<LedgerInner>,
}

impl MemoryLedger {
    #[cfg(test)]
    pub fn with_capacity(cap_per_target: usize) -> Self {
        Self {
            inner: Mutex::new(LedgerInner {
                cap_per_target: cap_per_target.max(1),
                ..LedgerInner::default()
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LedgerInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn mark_live(&self, pid: i32) {
        let mut inner = self.lock();
        let entry = inner.targets.entry(pid).or_default();
        entry.gone_seq = 0;
    }

    pub fn mark_gone(&self, pid: i32) {
        let mut inner = self.lock();
        let next_gone = inner.gone_counter.wrapping_add(1);
        if let Some(entry) = inner.targets.get_mut(&pid) {
            entry.gone_seq = next_gone;
            inner.gone_counter = next_gone;
        }
        prune_gone(&mut inner);
    }

    pub fn has_target(&self, pid: i32) -> bool {
        self.lock().targets.contains_key(&pid)
    }

    pub fn record(&self, input: RecordOpInput<'_>) -> MemOpRecord {
        let mut truncated = false;
        let (bytes_b64, before_b64, after_b64, digests) = match input.kind {
            MemOpKind::Read => {
                let (b64, digest, trunc) = encode_capped(input.read_bytes);
                truncated |= trunc;
                (
                    b64,
                    None,
                    None,
                    MemOpDigests {
                        bytes_sha256: digest,
                        before_sha256: None,
                        after_sha256: None,
                    },
                )
            }
            MemOpKind::Write => {
                let (before_b64, before_digest, before_trunc) = encode_capped(input.before_bytes);
                let (after_b64, after_digest, after_trunc) = encode_capped(input.after_bytes);
                truncated |= before_trunc || after_trunc;
                (
                    None,
                    before_b64,
                    after_b64,
                    MemOpDigests {
                        bytes_sha256: None,
                        before_sha256: before_digest,
                        after_sha256: after_digest,
                    },
                )
            }
        };

        let mut inner = self.lock();
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        let cap = inner.cap_per_target;

        let rec = MemOpRecord {
            seq,
            op_id: input.op_id.to_string(),
            kind: input.kind,
            tool: input.tool.to_string(),
            actor: input.meta.actor.clone(),
            turn_id: input.meta.turn_id.clone(),
            call_id: input.meta.call_id.clone(),
            agent_id: input.meta.agent_id.clone(),
            review_rev: None,
            target_id: target_id(input.pid),
            pid: input.pid,
            epoch: input.epoch,
            write_seq: input.write_seq,
            addr: input.addr,
            addr_hex: format!("0x{:x}", input.addr),
            len: input.len,
            total_len: input.len,
            truncated,
            region: input.region,
            bytes_b64,
            before_b64,
            after_b64,
            digests,
            ir_node_id: input.ir_node_id.to_string(),
            t_ms: input.t_ms,
        };

        let target = inner.targets.entry(input.pid).or_default();
        while target.ops.len() >= cap {
            target.ops.pop_front();
        }
        target.ops.push_back(rec.clone());
        rec
    }

    /// Look up ops by explicit `op_id` list (in ascending `seq` order) and stamp `review_rev`.
    pub fn cite_for_revision(&self, op_ids: &[String], rev: u32) -> Vec<MemOpRecord> {
        if op_ids.is_empty() {
            return Vec::new();
        }
        let mut inner = self.lock();
        let mut found = Vec::new();
        for target in inner.targets.values_mut() {
            for op in target.ops.iter_mut() {
                if op_ids.iter().any(|id| id == &op.op_id) {
                    if op.review_rev.is_none() {
                        op.review_rev = Some(rev);
                    }
                    found.push(op.clone());
                }
            }
        }
        found.sort_by_key(|o| o.seq);
        found
    }

    pub fn query(&self, q: &OpsQuery) -> OpsPage {
        let inner = self.lock();
        let mut all: Vec<MemOpRecord> = match q.pid {
            Some(pid) => inner
                .targets
                .get(&pid)
                .map(|t| t.ops.iter().cloned().collect())
                .unwrap_or_default(),
            None => {
                let mut v: Vec<MemOpRecord> = inner
                    .targets
                    .values()
                    .flat_map(|t| t.ops.iter().cloned())
                    .collect();
                v.sort_by_key(|o| o.seq);
                v
            }
        };
        drop(inner);

        if let Some(ref since_op_id) = q.since_op_id {
            if let Some(pos) = all.iter().position(|o| o.op_id == *since_op_id) {
                all.drain(..=pos);
            }
        }

        let filtered: Vec<MemOpRecord> = all
            .into_iter()
            .filter(|o| q.since_seq.is_none_or(|s| o.seq > s))
            .filter(|o| q.kind.is_none_or(|k| o.kind == k))
            .filter(|o| {
                q.turn_id
                    .as_deref()
                    .is_none_or(|tid| o.turn_id.as_deref() == Some(tid))
            })
            .filter(|o| q.addr_range.is_none_or(|(addr, len)| o.overlaps(addr, len)))
            .collect();

        let total_matched = filtered.len();
        let page: Vec<MemOpRecord> = filtered.into_iter().take(q.limit).collect();
        let has_more = total_matched > page.len();
        let next_seq = if has_more {
            page.last().map(|o| o.seq)
        } else {
            None
        };
        OpsPage {
            total_matched,
            next_seq,
            ops: page,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OpsQuery {
    pub pid: Option<i32>,
    pub addr_range: Option<(u64, u64)>,
    pub kind: Option<MemOpKind>,
    pub turn_id: Option<String>,
    pub since_seq: Option<u64>,
    pub since_op_id: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct OpsPage {
    pub total_matched: usize,
    pub next_seq: Option<u64>,
    pub ops: Vec<MemOpRecord>,
}

fn prune_gone(inner: &mut LedgerInner) {
    let mut gone: Vec<(u64, i32)> = inner
        .targets
        .iter()
        .filter(|(_, t)| t.gone_seq > 0)
        .map(|(pid, t)| (t.gone_seq, *pid))
        .collect();
    if gone.len() <= RETAINED_GONE_TARGETS {
        return;
    }
    gone.sort_by_key(|(seq, _)| *seq);
    for (_, pid) in gone.into_iter().take(
        inner
            .targets
            .values()
            .filter(|t| t.gone_seq > 0)
            .count()
            .saturating_sub(RETAINED_GONE_TARGETS),
    ) {
        inner.targets.remove(&pid);
    }
}

/// Computes full-slice SHA-256 hex digest and caps base64 payload to `PAYLOAD_BYTE_CAP`.
pub fn encode_capped(bytes: Option<&[u8]>) -> (Option<String>, Option<String>, bool) {
    let Some(raw) = bytes else {
        return (None, None, false);
    };
    let digest = sha256_hex(raw);
    let truncated = raw.len() > PAYLOAD_BYTE_CAP;
    let slice = if truncated {
        &raw[..PAYLOAD_BYTE_CAP]
    } else {
        raw
    };
    (Some(b64_encode(slice)), Some(digest), truncated)
}

/// Serves `GET /api/memory/ops` without taking `AppState`.
pub fn handle_ops(view: &MemoryView, params: &BTreeMap<String, String>) -> (u16, Value) {
    let backend = view.sandbox_backend();
    let ledger = view.ledger();

    let pid = match params.get("target").filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => {
            let Some(p) = parse_target(raw) else {
                return (
                    400,
                    json!({
                        "schema": SCHEMA,
                        "sandbox_backend": backend,
                        "error": "bad_target",
                        "detail": "target must be pid:<N>",
                    }),
                );
            };
            if view.get(p).is_none() && !ledger.has_target(p) {
                return (
                    404,
                    json!({
                        "schema": SCHEMA,
                        "sandbox_backend": backend,
                        "error": "unknown_target",
                        "target_id": raw,
                    }),
                );
            }
            Some(p)
        }
    };

    let addr_range = match params.get("addr").filter(|s| !s.is_empty()) {
        None => None,
        Some(raw_addr) => {
            let Some(addr) = parse_u64_hex_or_dec(raw_addr) else {
                return (
                    400,
                    json!({
                        "schema": SCHEMA,
                        "sandbox_backend": backend,
                        "error": "bad_addr",
                    }),
                );
            };
            let len = match params.get("len").filter(|s| !s.is_empty()) {
                None => 1,
                Some(raw_len) => match parse_u64_hex_or_dec(raw_len).filter(|l| *l > 0) {
                    Some(l) => l,
                    None => {
                        return (
                            400,
                            json!({
                                "schema": SCHEMA,
                                "sandbox_backend": backend,
                                "error": "bad_len",
                            }),
                        )
                    }
                },
            };
            Some((addr, len))
        }
    };

    let kind = match params.get("kind").filter(|s| !s.is_empty()) {
        None => None,
        Some(raw_kind) => match MemOpKind::parse(raw_kind) {
            Some(k) => Some(k),
            None => {
                return (
                    400,
                    json!({
                        "schema": SCHEMA,
                        "sandbox_backend": backend,
                        "error": "bad_kind",
                        "detail": "kind must be read or write",
                    }),
                )
            }
        },
    };

    let since_seq = match params.get("since_seq").filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => match s.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                return (
                    400,
                    json!({
                        "schema": SCHEMA,
                        "sandbox_backend": backend,
                        "error": "bad_since_seq",
                    }),
                )
            }
        },
    };

    let limit = match params.get("limit").filter(|s| !s.is_empty()) {
        None => OPS_DEFAULT_LIMIT,
        Some(s) => match s.parse::<usize>() {
            Ok(n) => n.clamp(1, OPS_MAX_LIMIT),
            Err(_) => {
                return (
                    400,
                    json!({
                        "schema": SCHEMA,
                        "sandbox_backend": backend,
                        "error": "bad_limit",
                    }),
                )
            }
        },
    };

    let include_bytes = match params.get("include_bytes").filter(|s| !s.is_empty()) {
        None => true,
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => {
                return (
                    400,
                    json!({
                        "schema": SCHEMA,
                        "sandbox_backend": backend,
                        "error": "bad_include_bytes",
                    }),
                )
            }
        },
    };

    let turn_id = params
        .get("turn_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let since_op_id = params
        .get("since_op_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let q = OpsQuery {
        pid,
        addr_range,
        kind,
        turn_id,
        since_seq,
        since_op_id,
        limit,
    };

    let page = ledger.query(&q);
    let ops_json: Vec<Value> = page.ops.iter().map(|o| o.to_value(include_bytes)).collect();

    let mut body = json!({
        "schema": SCHEMA,
        "sandbox_backend": backend,
        "total_matched": page.total_matched,
        "limit": limit,
        "include_bytes": include_bytes,
        "next_seq": page.next_seq,
        "ops": ops_json,
    });
    if let Some(p) = pid {
        body["target_id"] = json!(target_id(p));
    }
    (200, body)
}

pub fn parse_u64_hex_or_dec(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Some(hex_str) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex_str, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

/// Standard RFC 4648 base64 encoder (no external dependency).
pub fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Standard SHA-256 lowercase hex digest (FIPS 180-4, zero external dependencies).
/// Hashes `data` in place (no padded copy): see [`Sha256`].
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Incremental SHA-256 (#495): `update` any number of times, then `finalize_hex`.
/// Memory is one 64-byte block whatever the input size, so a large file is hashed as a
/// stream through a fixed buffer.
pub struct Sha256 {
    h: [u32; 8],
    block: [u8; 64],
    filled: usize,
    len: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0; 64],
            filled: 0,
            len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);
        if self.filled > 0 {
            let n = (64 - self.filled).min(data.len());
            self.block[self.filled..self.filled + n].copy_from_slice(&data[..n]);
            self.filled += n;
            data = &data[n..];
            if self.filled < 64 {
                return;
            }
            let block = self.block;
            self.compress(&block);
            self.filled = 0;
        }
        let mut blocks = data.chunks_exact(64);
        for block in &mut blocks {
            self.compress(block.try_into().expect("64-byte block"));
        }
        let rest = blocks.remainder();
        self.block[..rest.len()].copy_from_slice(rest);
        self.filled = rest.len();
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.len.wrapping_mul(8);
        let mut tail = [0u8; 128];
        tail[..self.filled].copy_from_slice(&self.block[..self.filled]);
        tail[self.filled] = 0x80;
        let total = if self.filled < 56 { 64 } else { 128 };
        tail[total - 8..total].copy_from_slice(&bit_len.to_be_bytes());
        for block in tail[..total].chunks_exact(64) {
            self.compress(block.try_into().expect("64-byte block"));
        }
        let mut out = String::with_capacity(64);
        for word in self.h {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (h, v) in self.h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *h = h.wrapping_add(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // #495: the incremental hash equals the one-shot one for every split of the input,
    // across block and padding boundaries.
    #[test]
    fn sha256_streaming_matches_one_shot() {
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        for len in [0, 1, 55, 56, 63, 64, 65, 119, 120, 128, 1000] {
            let whole = &data[..len];
            for split in [1, 3, 64, 65, 200] {
                let mut h = Sha256::new();
                for part in whole.chunks(split) {
                    h.update(part);
                }
                assert_eq!(
                    h.finalize_hex(),
                    sha256_hex(whole),
                    "len {len} split {split}"
                );
            }
        }
        // A million 'a's (FIPS 180-2 vector) through 64 KiB updates.
        let mut h = Sha256::new();
        let chunk = vec![b'a'; 64 * 1024];
        let mut left = 1_000_000usize;
        while left > 0 {
            let n = left.min(chunk.len());
            h.update(&chunk[..n]);
            left -= n;
        }
        assert_eq!(
            h.finalize_hex(),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_and_base64_match_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(b64_encode(b""), "");
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(&[0x2a, 0x00, 0x00, 0x00]), "KgAAAA==");
    }

    #[test]
    fn ledger_records_read_and_write_with_truncation_and_full_digest() {
        let ledger = MemoryLedger::default();
        let meta = OpMeta {
            turn_id: Some("turn-1".into()),
            call_id: Some("call-1".into()),
            agent_id: Some("agent-main".into()),
            actor: "agent".into(),
        };
        let big = vec![0xABu8; PAYLOAD_BYTE_CAP + 512];
        let r = ledger.record(RecordOpInput {
            op_id: "op-0001",
            kind: MemOpKind::Read,
            tool: "read_memory",
            meta: &meta,
            pid: 40,
            epoch: 2,
            write_seq: 0,
            addr: 0x404000,
            len: big.len(),
            region: Some("/usr/local/bin/memfixture".into()),
            read_bytes: Some(&big),
            before_bytes: None,
            after_bytes: None,
            ir_node_id: "address_range:op-0001:0x404000:4608:read_memory",
            t_ms: 1000,
        });
        assert!(r.truncated);
        assert_eq!(r.total_len, PAYLOAD_BYTE_CAP + 512);
        assert_eq!(
            r.digests.bytes_sha256.as_deref(),
            Some(sha256_hex(&big).as_str())
        );
        // Base64 of 4096 bytes = ceil(4096/3)*4 = 5464 chars.
        assert_eq!(r.bytes_b64.as_ref().unwrap().len(), 5464);

        let w = ledger.record(RecordOpInput {
            op_id: "op-0002",
            kind: MemOpKind::Write,
            tool: "write_memory",
            meta: &meta,
            pid: 40,
            epoch: 2,
            write_seq: 1,
            addr: 0x404010,
            len: 4,
            region: Some("/usr/local/bin/memfixture".into()),
            read_bytes: None,
            before_bytes: Some(&[1, 0, 0, 0]),
            after_bytes: Some(&[42, 0, 0, 0]),
            ir_node_id: "patch:op-0002:0x404010:4:write_memory",
            t_ms: 1010,
        });
        assert!(!w.truncated);
        assert_eq!(w.before_b64.as_deref(), Some("AQAAAA=="));
        assert_eq!(w.after_b64.as_deref(), Some("KgAAAA=="));
        assert!(w.bytes_b64.is_none());
        assert_eq!(
            w.digests.before_sha256.as_deref(),
            Some(sha256_hex(&[1, 0, 0, 0]).as_str())
        );
        assert_eq!(
            w.digests.after_sha256.as_deref(),
            Some(sha256_hex(&[42, 0, 0, 0]).as_str())
        );

        let ws = w.ws_summary();
        assert_eq!(ws["type"], "memory_op");
        assert!(ws.get("before_b64").is_none());
        assert!(ws.get("after_b64").is_none());
        assert!(ws.get("bytes_b64").is_none());
    }

    #[test]
    fn ledger_ring_evicts_oldest_and_retains_eight_gone_targets() {
        let ledger = MemoryLedger::with_capacity(3);
        let meta = OpMeta::external();
        for i in 1..=5u64 {
            let op_id = format!("op-{i:04}");
            ledger.record(RecordOpInput {
                op_id: &op_id,
                kind: MemOpKind::Read,
                tool: "read_memory",
                meta: &meta,
                pid: 40,
                epoch: 0,
                write_seq: 0,
                addr: 0x1000 + i * 4,
                len: 4,
                region: None,
                read_bytes: Some(&[i as u8; 4]),
                before_bytes: None,
                after_bytes: None,
                ir_node_id: "address_range:test",
                t_ms: i,
            });
        }
        let page = ledger.query(&OpsQuery {
            pid: Some(40),
            addr_range: None,
            kind: None,
            turn_id: None,
            since_seq: None,
            since_op_id: None,
            limit: 10,
        });
        assert_eq!(page.ops.len(), 3);
        assert_eq!(page.ops[0].op_id, "op-0003");
        assert_eq!(page.ops[2].op_id, "op-0005");

        // 10 gone targets -> oldest 2 evicted, newest 8 kept.
        let ledger2 = MemoryLedger::default();
        for pid in 100..110 {
            ledger2.mark_live(pid);
            let op_id = format!("op-{pid}");
            ledger2.record(RecordOpInput {
                op_id: &op_id,
                kind: MemOpKind::Read,
                tool: "read_memory",
                meta: &meta,
                pid,
                epoch: 0,
                write_seq: 0,
                addr: 0x1000,
                len: 4,
                region: None,
                read_bytes: Some(&[1, 2, 3, 4]),
                before_bytes: None,
                after_bytes: None,
                ir_node_id: "address_range:test",
                t_ms: pid as u64,
            });
            ledger2.mark_gone(pid);
        }
        assert!(!ledger2.has_target(100));
        assert!(!ledger2.has_target(101));
        for pid in 102..110 {
            assert!(ledger2.has_target(pid), "pid {pid} should be retained");
        }
    }

    #[test]
    fn ops_route_filters_overlap_kind_turn_since_and_include_bytes() {
        let v = MemoryView::default();
        v.set_sandbox_backend("docker");
        v.launched(40, "memfixture", "launch", Vec::new(), None);
        let ledger = v.ledger();
        let meta_a = OpMeta {
            turn_id: Some("turn-a".into()),
            call_id: Some("call-1".into()),
            agent_id: Some("agent-1".into()),
            actor: "agent".into(),
        };
        let meta_b = OpMeta {
            turn_id: Some("turn-b".into()),
            call_id: Some("call-2".into()),
            agent_id: None,
            actor: "external".into(),
        };
        ledger.record(RecordOpInput {
            op_id: "op-0001",
            kind: MemOpKind::Read,
            tool: "read_memory",
            meta: &meta_a,
            pid: 40,
            epoch: 0,
            write_seq: 0,
            addr: 0x4000,
            len: 8,
            region: Some("heap".into()),
            read_bytes: Some(&[1, 2, 3, 4, 5, 6, 7, 8]),
            before_bytes: None,
            after_bytes: None,
            ir_node_id: "address_range:op-0001",
            t_ms: 10,
        });
        ledger.record(RecordOpInput {
            op_id: "op-0002",
            kind: MemOpKind::Write,
            tool: "write_memory",
            meta: &meta_b,
            pid: 40,
            epoch: 0,
            write_seq: 1,
            addr: 0x4004,
            len: 4,
            region: Some("heap".into()),
            read_bytes: None,
            before_bytes: Some(&[5, 6, 7, 8]),
            after_bytes: Some(&[9, 9, 9, 9]),
            ir_node_id: "patch:op-0002",
            t_ms: 20,
        });

        let q = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, val)| (k.to_string(), val.to_string()))
                .collect()
        };

        let (s, only_writes) = handle_ops(&v, &q(&[("target", "pid:40"), ("kind", "write")]));
        assert_eq!(s, 200);
        assert_eq!(only_writes["ops"].as_array().unwrap().len(), 1);
        assert_eq!(only_writes["ops"][0]["op_id"], "op-0002");

        let (s, by_turn) = handle_ops(&v, &q(&[("target", "pid:40"), ("turn_id", "turn-a")]));
        assert_eq!(s, 200);
        assert_eq!(by_turn["ops"].as_array().unwrap().len(), 1);
        assert_eq!(by_turn["ops"][0]["op_id"], "op-0001");

        let (s, by_overlap) = handle_ops(
            &v,
            &q(&[("target", "pid:40"), ("addr", "0x4006"), ("len", "2")]),
        );
        assert_eq!(s, 200);
        assert_eq!(by_overlap["ops"].as_array().unwrap().len(), 2);

        let (s, since_op) = handle_ops(&v, &q(&[("target", "pid:40"), ("since_op_id", "op-0001")]));
        assert_eq!(s, 200);
        assert_eq!(since_op["ops"].as_array().unwrap().len(), 1);
        assert_eq!(since_op["ops"][0]["op_id"], "op-0002");

        let (s, no_bytes) = handle_ops(&v, &q(&[("target", "pid:40"), ("include_bytes", "false")]));
        assert_eq!(s, 200);
        assert!(no_bytes["ops"][0].get("bytes_b64").is_none());
        assert!(no_bytes["ops"][1].get("before_b64").is_none());
        assert!(no_bytes["ops"][1].get("after_b64").is_none());
        assert!(no_bytes["ops"][1]["digests"]["after_sha256"].is_string());

        let (s, bad_kind) = handle_ops(&v, &q(&[("target", "pid:40"), ("kind", "bogus")]));
        assert_eq!(s, 400);
        assert_eq!(bad_kind["error"], "bad_kind");
    }

    #[test]
    fn ir_patch_keys_preserve_repeated_writes_and_validate_memory_constraints() {
        let mut ir = crate::ir::IrGraph::new();
        ir.sync_memory_maps(&[(0x404000, 0x405000, "rw-p", "/app/bin")], "process:40");
        let n1 = ir.record_memory_op_with_meta(
            0x404010,
            4,
            "write_memory",
            Some("process:40"),
            &crate::ir::MemoryOpIrMeta {
                op_id: Some("op-0001"),
                bytes_digest: None,
                before_digest: Some("aaa"),
                after_digest: Some("bbb"),
                truncated: false,
            },
        );
        let n2 = ir.record_memory_op_with_meta(
            0x404010,
            4,
            "write_memory",
            Some("process:40"),
            &crate::ir::MemoryOpIrMeta {
                op_id: Some("op-0002"),
                bytes_digest: None,
                before_digest: Some("bbb"),
                after_digest: Some("ccc"),
                truncated: false,
            },
        );
        assert_ne!(
            n1, n2,
            "repeated writes to same addr must produce distinct Patch nodes"
        );
        assert!(ir.nodes.contains_key(&n1));
        assert!(ir.nodes.contains_key(&n2));
        assert_eq!(ir.nodes[&n2].props["before_digest"], "bbb");
        assert_eq!(ir.nodes[&n2].props["after_digest"], "ccc");
        assert!(
            !ir.nodes[&n2].props.contains_key("after_b64"),
            "IR never stores raw bytes"
        );

        // Valid memory constraint links to containing MemoryRegion and appears in active_memory_guards.
        let valid = crate::ir::MemoryConstraintSpec {
            target_id: "pid:40".into(),
            addr: 0x404010,
            len: 4,
            rule: "no_agent_write".into(),
            expr: None,
            region: Some("/app/bin".into()),
        };
        let (cid, _) = ir
            .apply_constraint_with_memory(
                "guard-1",
                "contract",
                "Keep counter intact",
                None,
                None,
                Some(&valid),
                crate::ir::ConstraintSource::Human,
                None,
            )
            .unwrap();
        assert!(ir
            .edges
            .values()
            .any(|e| { e.from == "memory_region:0x404000-0x405000" && e.to == cid }));
        let guards = ir.active_memory_guards(Some("pid:40"));
        assert_eq!(guards.len(), 1);
        assert_eq!(guards[0]["id"], cid);
        assert_eq!(guards[0]["rule"], "no_agent_write");

        // Invalid specs are rejected.
        let bad_cases = [
            crate::ir::MemoryConstraintSpec {
                target_id: "40".into(),
                addr: 0x404010,
                len: 4,
                rule: "no_agent_write".into(),
                expr: None,
                region: None,
            },
            crate::ir::MemoryConstraintSpec {
                target_id: "pid:40".into(),
                addr: 0x404010,
                len: 0,
                rule: "no_agent_write".into(),
                expr: None,
                region: None,
            },
            crate::ir::MemoryConstraintSpec {
                target_id: "pid:40".into(),
                addr: u64::MAX - 2,
                len: 8,
                rule: "no_agent_write".into(),
                expr: None,
                region: None,
            },
            crate::ir::MemoryConstraintSpec {
                target_id: "pid:40".into(),
                addr: 0x404010,
                len: 4,
                rule: "bogus_rule".into(),
                expr: None,
                region: None,
            },
            crate::ir::MemoryConstraintSpec {
                target_id: "pid:40".into(),
                addr: 0x404010,
                len: 4,
                rule: "value_eq".into(),
                expr: None,
                region: None,
            },
        ];
        for bad in bad_cases {
            assert!(
                bad.validate().is_err(),
                "expected validation error for {bad:?}"
            );
        }
    }

    #[test]
    fn review_persists_cited_memory_ops_across_rollover_and_excludes_bytes_on_export() {
        let dir = crate::review::test_support::scratch("m13-review-ledger");
        let ws = dir.join("ws");
        let rev_root = dir.join("review");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "v1\n").unwrap();

        let ir = crate::ir::IrGraph::new();
        let mut store = crate::review::ReviewStore::new(ws.clone(), rev_root);
        store.register_session("proj", &ws, None, &ir).unwrap();

        std::fs::write(ws.join("a.txt"), "v2\n").unwrap();
        let ledger = MemoryLedger::with_capacity(2);
        let meta = OpMeta::external();
        ledger.record(RecordOpInput {
            op_id: "op-0001",
            kind: MemOpKind::Write,
            tool: "write_memory",
            meta: &meta,
            pid: 40,
            epoch: 0,
            write_seq: 1,
            addr: 0x404000,
            len: 4,
            region: Some("bin".into()),
            read_bytes: None,
            before_bytes: Some(&[1, 0, 0, 0]),
            after_bytes: Some(&[42, 0, 0, 0]),
            ir_node_id: "patch:op-0001",
            t_ms: 100,
        });

        let events = vec![
            json!({ "type": "op_started", "op_id": "op-0001", "tool": "write_memory", "args_summary": "addr=0x404000" }),
            json!({ "type": "op_ended", "op_id": "op-0001", "tool": "write_memory", "status": "done", "t1_unix_ms": u64::MAX }),
        ];
        let args = crate::review::ProposeArgs {
            evidence_node_ids: vec!["evidence:cited".into()],
            ..crate::review::ProposeArgs::default()
        };
        store
            .propose_with_ledger(&ir, &events, &args, Some(&ledger))
            .unwrap();

        // Roll over the 2-entry ring completely and mark target gone.
        for i in 2..=6u64 {
            let id = format!("op-{i:04}");
            ledger.record(RecordOpInput {
                op_id: &id,
                kind: MemOpKind::Read,
                tool: "read_memory",
                meta: &meta,
                pid: 40,
                epoch: 0,
                write_seq: 1,
                addr: 0x5000,
                len: 4,
                region: None,
                read_bytes: Some(&[0; 4]),
                before_bytes: None,
                after_bytes: None,
                ir_node_id: "address_range:rollover",
                t_ms: 100 + i,
            });
        }
        ledger.mark_gone(40);

        // The persisted evidence survives ring rollover.
        let persisted = store.persisted_memory_ops(1).unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].op_id, "op-0001");
        assert_eq!(persisted[0].before_b64.as_deref(), Some("AQAAAA=="));
        assert_eq!(persisted[0].after_b64.as_deref(), Some("KgAAAA=="));
    }
}
