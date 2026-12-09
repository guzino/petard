// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `/api/memory/read`, `/read_batch`, and `/eval`: byte reads gated on the
//! registry's target state and epoch, served without the `AppState` lock.

use super::source::ReadChunk;
use super::{target_id, MemRegion, MemoryView, TargetSnapshot, TargetState, SCHEMA};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const READ_MAX: u64 = 64 * 1024;
pub const BATCH_MAX_RANGES: usize = 64;
pub const BATCH_MAX_TOTAL: u64 = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Consistency {
    Stopped,
    Torn,
}

impl Consistency {
    fn label(self) -> &'static str {
        match self {
            Consistency::Stopped => "stopped",
            Consistency::Torn => "torn",
        }
    }
}

type Reply = (u16, Value);

/// Byte reader behind the routes: `ProcPtraceSource::read` in production.
pub type Source = fn(i32, u64, usize, &[MemRegion], &BTreeMap<u64, u8>) -> ReadChunk;

/// State and epoch gate shared by every byte route.
fn gate(t: &TargetSnapshot, epoch: Option<u64>, live: bool) -> Result<Consistency, Reply> {
    let consistency = match t.state {
        TargetState::Stopped => Consistency::Stopped,
        TargetState::Running if live => Consistency::Torn,
        other => {
            return Err((
                409,
                json!({ "reason": other, "target_id": target_id(t.pid), "current_epoch": t.epoch }),
            ))
        }
    };
    if let Some(e) = epoch.filter(|e| *e != t.epoch) {
        return Err((
            409,
            json!({
                "reason": "epoch_mismatch",
                "target_id": target_id(t.pid),
                "requested_epoch": e,
                "current_epoch": t.epoch,
            }),
        ));
    }
    Ok(consistency)
}

/// A stopped read is only valid if the target did not resume or get written meanwhile.
fn recheck(
    view: &MemoryView,
    before: &TargetSnapshot,
    c: Consistency,
) -> Result<TargetSnapshot, Reply> {
    let after = view.get(before.pid).ok_or((
        404,
        json!({ "error": "unknown_target", "target_id": target_id(before.pid) }),
    ))?;
    if c == Consistency::Stopped
        && (after.state != TargetState::Stopped
            || after.epoch != before.epoch
            || after.write_seq != before.write_seq)
    {
        return Err((
            409,
            json!({
                "reason": if after.state == TargetState::Running { "running" } else { "epoch_mismatch" },
                "target_id": target_id(after.pid),
                "requested_epoch": before.epoch,
                "current_epoch": after.epoch,
            }),
        ));
    }
    Ok(after)
}

fn parse_u64(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u64::from_str_radix(h, 16).ok(),
        None => s.parse().ok(),
    }
}

fn check_range(addr: u64, len: u64) -> Result<(), Reply> {
    if len == 0 || len > READ_MAX {
        return Err((
            400,
            json!({ "error": "bad_len", "detail": format!("len must be 1..={READ_MAX}") }),
        ));
    }
    if addr.checked_add(len).is_none() {
        return Err((
            400,
            json!({ "error": "bad_range", "detail": "addr + len overflows" }),
        ));
    }
    Ok(())
}

fn chunk_json(c: &ReadChunk) -> Value {
    json!({
        "addr": c.addr,
        "addr_hex": format!("0x{:x}", c.addr),
        "len": c.bytes.len(),
        "bytes_hex": hex::encode(&c.bytes),
        "holes": c.holes,
        "masked_breakpoints": c.masked,
    })
}

fn head(view: &MemoryView, t: &TargetSnapshot, c: Consistency) -> serde_json::Map<String, Value> {
    let v = json!({
        "schema": SCHEMA,
        "sandbox_backend": view.sandbox_backend(),
        "target_id": target_id(t.pid),
        "pid": t.pid,
        "state": t.state,
        "epoch": t.epoch,
        "write_seq": t.write_seq,
        "consistency": c.label(),
        "fresh": c == Consistency::Stopped,
        "torn": c == Consistency::Torn,
    });
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

fn read_one(src: Source, t: &TargetSnapshot, addr: u64, len: u64) -> ReadChunk {
    let task = read_task(t.pid, t.via);
    src(task, addr, len as usize, &t.regions, &t.bp_shadow)
}

/// The task to read through, chosen at read time: `via` while it is still a live thread
/// of the target, else another live thread of it, else the pid. `via` dates from the last
/// stop, so a torn read can come after that thread ended, or after its tid went to an
/// unrelated process (#594).
fn read_task(pid: i32, via: i32) -> i32 {
    let live = |tid: i32| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat"));
        let state = stat.ok().and_then(|s| {
            let (_, rest) = s.rsplit_once(')')?;
            rest.trim_start().chars().next()
        });
        state.is_some_and(|c| !matches!(c, 'Z' | 'X'))
    };
    if live(via) {
        return via;
    }
    let mut tids: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    tids.sort_unstable();
    tids.into_iter().find(|&t| live(t)).unwrap_or(pid)
}

pub fn read_body(
    view: &MemoryView,
    src: Source,
    t: &TargetSnapshot,
    params: &BTreeMap<String, String>,
) -> Reply {
    let num = |k: &str| {
        params
            .get(k)
            .filter(|s| !s.is_empty())
            .map(|s| parse_u64(s))
    };
    let addr = match num("addr") {
        Some(Some(a)) => a,
        Some(None) => return (400, json!({ "error": "bad_addr" })),
        None => return (400, json!({ "error": "addr_required" })),
    };
    let len = match num("len") {
        Some(Some(l)) => l,
        Some(None) => return (400, json!({ "error": "bad_len" })),
        None => return (400, json!({ "error": "len_required" })),
    };
    let epoch = match num("epoch") {
        Some(Some(e)) => Some(e),
        Some(None) => return (400, json!({ "error": "bad_epoch" })),
        None => None,
    };
    let live = matches!(params.get("live").map(String::as_str), Some("1" | "true"));
    if let Err(r) = check_range(addr, len) {
        return r;
    }
    let c = match gate(t, epoch, live) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let chunk = read_one(src, t, addr, len);
    let after = match recheck(view, t, c) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mut body = head(view, &after, c);
    if let Value::Object(m) = chunk_json(&chunk) {
        body.extend(m);
    }
    (200, Value::Object(body))
}

#[derive(Deserialize)]
struct BatchReq {
    target: Option<String>,
    epoch: Option<u64>,
    #[serde(default)]
    live: bool,
    #[serde(default)]
    ranges: Vec<RangeReq>,
}

#[derive(Deserialize)]
struct RangeReq {
    addr: Value,
    len: u64,
}

fn addr_of(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str().and_then(parse_u64))
}

pub fn read_batch(view: &MemoryView, src: Source, body: &[u8]) -> Reply {
    let req: BatchReq = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return (400, json!({ "error": "bad_body", "detail": e.to_string() })),
    };
    if req.ranges.is_empty() || req.ranges.len() > BATCH_MAX_RANGES {
        return (
            400,
            json!({ "error": "bad_ranges", "detail": format!("1..={BATCH_MAX_RANGES} ranges") }),
        );
    }
    let mut ranges = Vec::with_capacity(req.ranges.len());
    let mut total = 0u64;
    for r in &req.ranges {
        let Some(addr) = addr_of(&r.addr) else {
            return (400, json!({ "error": "bad_addr" }));
        };
        if let Err(e) = check_range(addr, r.len) {
            return e;
        }
        total += r.len;
        ranges.push((addr, r.len));
    }
    if total > BATCH_MAX_TOTAL {
        return (
            400,
            json!({ "error": "batch_too_large", "detail": format!("total len must be <= {BATCH_MAX_TOTAL}") }),
        );
    }
    let params = target_param(req.target);
    super::with_target(view, &params, |t| {
        let c = match gate(&t, req.epoch, req.live) {
            Ok(c) => c,
            Err(r) => return r,
        };
        let results: Vec<Value> = ranges
            .iter()
            .map(|(a, l)| chunk_json(&read_one(src, &t, *a, *l)))
            .collect();
        let after = match recheck(view, &t, c) {
            Ok(a) => a,
            Err(r) => return r,
        };
        let mut body = head(view, &after, c);
        body.insert("total_len".into(), json!(total));
        body.insert("results".into(), json!(results));
        (200, Value::Object(body))
    })
}

#[derive(Deserialize)]
struct EvalReq {
    target: Option<String>,
    expr: String,
    epoch: Option<u64>,
}

pub fn eval(view: &MemoryView, src: Source, body: &[u8]) -> Reply {
    let req: EvalReq = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return (400, json!({ "error": "bad_body", "detail": e.to_string() })),
    };
    let params = target_param(req.target);
    super::with_target(view, &params, |t| {
        let c = match gate(&t, req.epoch, false) {
            Ok(c) => c,
            Err(r) => return r,
        };
        let Some(regs) = t.regs.as_ref() else {
            return (
                409,
                json!({ "reason": "no_regs", "target_id": target_id(t.pid) }),
            );
        };
        // Registers and memory of the view only: no symbol tables here.
        let mut lookup = crate::eval::no_symbols;
        let result = crate::eval::evaluate_expr(&req.expr, &regs.regs, &mut lookup, |addr, len| {
            let end = addr
                .checked_add(len as u64)
                .ok_or_else(|| anyhow::anyhow!("address overflow at 0x{addr:x}"))?;
            let chunk = read_one(src, &t, addr, end - addr);
            match chunk.holes.first() {
                Some(h) => Err(anyhow::anyhow!(
                    "unreadable ({}) at 0x{:x}",
                    h.reason,
                    h.addr
                )),
                None => Ok(chunk.bytes),
            }
        });
        let after = match recheck(view, &t, c) {
            Ok(a) => a,
            Err(r) => return r,
        };
        match result {
            Ok(v) => {
                let mut body = head(view, &after, c);
                body.insert("result".into(), v);
                (200, Value::Object(body))
            }
            Err(e) => (
                400,
                json!({ "error": "eval_failed", "detail": format!("{e:#}"), "expr": req.expr }),
            ),
        }
    })
}

fn target_param(target: Option<String>) -> BTreeMap<String, String> {
    target
        .map(|t| BTreeMap::from([("target".to_string(), t)]))
        .unwrap_or_default()
}
