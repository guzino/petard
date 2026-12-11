// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Structured focus hints on op events (#855): where an op acts, so a follower (the UI's
//! Follow agent mode, #853) does not parse `args_summary` text.
//!
//! `op_started` carries what the arguments say (`addr`, `len` of a memory tool);
//! `op_ended` what the result adds (`pc`, `tid`, `breakpoint_id`, `fault_addr` from the
//! stop, the IR node the op made or updated, a `project` revision). Only addresses, ids,
//! lengths and workspace-relative paths: never data, values, expressions or strings the
//! op read or wrote. A host op's focus (`/events/host_op`) passes `sanitize_host`, which
//! keeps only the same kinds of fields.

use crate::ir::{IrGraph, NodeKind};
use crate::text_guard::{token_shaped, workspace_relative};
use serde_json::{json, Map, Value};

/// Tools whose `addr` and `len` arguments name the memory they act on.
const MEMORY_TOOLS: &[&str] = &[
    "read_memory",
    "write_memory",
    "telescope",
    "who_points_to",
    "pin_memory",
    "heap_chunk",
    "addr_info",
];

/// Add `focus` to an op event when it has a field.
pub fn attach(event: &mut Value, focus: Option<Value>) {
    let Some(focus) = focus.filter(|f| f.as_object().is_some_and(|o| !o.is_empty())) else {
        return;
    };
    if let Some(obj) = event.as_object_mut() {
        obj.insert("focus".into(), focus);
    }
}

/// A number, or a string in hex (`0x...`) or decimal. Symbols and expressions (`$rsp`,
/// `main+4`) are not addresses here: the end event has the resolved one.
fn number(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => {
            let s = s.trim();
            match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                Some(h) => u64::from_str_radix(h, 16).ok(),
                None => s.parse().ok(),
            }
        }
        _ => None,
    }
}

fn put_addr(out: &mut Map<String, Value>, key: &str, addr: u64) {
    out.insert(key.into(), json!(addr));
    out.insert(format!("{key}_hex"), json!(format!("0x{addr:x}")));
}

fn finish(out: Map<String, Value>) -> Option<Value> {
    (!out.is_empty()).then_some(Value::Object(out))
}

/// A kept breakpoint spec's id (`plan:N`, #438), and nothing else.
fn plan_id(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    let n = s.strip_prefix("plan:")?;
    (!n.is_empty() && n.len() <= 20 && n.bytes().all(|b| b.is_ascii_digit())).then(|| s.to_string())
}

/// Tools that take or report a kept breakpoint spec.
const PLAN_TOOLS: &[&str] = &["set_breakpoint", "remove_breakpoint", "catch_syscall"];

/// The focus of `tool` called with `args`, for `op_started`.
pub fn on_start(tool: &str, args: &Value) -> Option<Value> {
    let mut out = Map::new();
    if tool == "remove_breakpoint" {
        if let Some(id) = args.get("id").and_then(Value::as_u64) {
            out.insert("breakpoint_id".into(), json!(id));
        }
        if let Some(p) = plan_id(args.get("plan_id")) {
            out.insert("plan_id".into(), json!(p));
        }
    }
    if MEMORY_TOOLS.contains(&tool) {
        if let Some(addr) = number(args.get("addr")) {
            put_addr(&mut out, "addr", addr);
        }
        let len = match tool {
            "telescope" => number(args.get("words")).map(|w| w.saturating_mul(8)),
            _ => number(args.get("len")),
        };
        if let Some(len) = len {
            out.insert("len".into(), json!(len));
        }
    }
    if let Some(id) =
        number(args.get("pin_id")).filter(|_| tool.contains("pin") || tool == "memory_diff")
    {
        out.insert("pin_id".into(), json!(id));
    }
    finish(out)
}

/// The IR node of runtime breakpoint `id`.
fn breakpoint_node(ir: &IrGraph, id: u64) -> Option<String> {
    ir.nodes
        .values()
        .find(|n| {
            n.kind == NodeKind::Breakpoint
                && n.props.get("runtime_id").and_then(Value::as_u64) == Some(id)
        })
        .map(|n| n.id.clone())
}

/// The focus `tool`'s result adds, for `op_ended`.
pub fn on_end(tool: &str, args: &Value, result: &Value, ir: &IrGraph) -> Option<Value> {
    let mut out = Map::new();
    if let Some(stop) = result.get("stop_reason").filter(|s| s.is_object()) {
        if let Some(pc) = number(stop.get("pc")) {
            put_addr(&mut out, "pc", pc);
        }
        if let Some(tid) = stop.get("tid").and_then(Value::as_i64) {
            out.insert("tid".into(), json!(tid));
        }
        if let Some(id) = stop.get("breakpoint_id").and_then(Value::as_u64) {
            out.insert("breakpoint_id".into(), json!(id));
            if let Some(node) = breakpoint_node(ir, id) {
                out.insert("ir_node_id".into(), json!(node));
            }
        }
        let fault = number(stop.get("fault").and_then(|f| f.get("addr")))
            .or_else(|| number(stop.get("siginfo").and_then(|s| s.get("addr"))));
        if let Some(addr) = fault {
            put_addr(&mut out, "fault_addr", addr);
        }
    }
    if MEMORY_TOOLS.contains(&tool) {
        // The address the tool resolved (a symbol or expression argument has none at the
        // start).
        if let Some(addr) = number(result.get("addr")) {
            put_addr(&mut out, "addr", addr);
        }
        if let Some(len) = number(result.get("len")).or_else(|| number(result.get("bytes_written")))
        {
            out.insert("len".into(), json!(len));
        }
    }
    match tool {
        "remove_breakpoint" => {
            if let Some(id) = args.get("id").and_then(Value::as_u64) {
                out.insert("breakpoint_id".into(), json!(id));
            }
        }
        "set_breakpoint" => {
            if let Some(id) = result.get("id").and_then(Value::as_u64) {
                out.insert("breakpoint_id".into(), json!(id));
                if let Some(node) = breakpoint_node(ir, id) {
                    out.insert("ir_node_id".into(), json!(node));
                }
            }
        }
        "select_thread" => {
            let tid = result
                .get("tid")
                .and_then(Value::as_i64)
                .or_else(|| args.get("tid").and_then(Value::as_i64));
            if let Some(tid) = tid {
                out.insert("tid".into(), json!(tid));
                let node = IrGraph::stable_id(NodeKind::Thread, &tid.to_string());
                if ir.nodes.contains_key(&node) {
                    out.insert("ir_node_id".into(), json!(node));
                }
            }
        }
        "project" => {
            if let Some(rev) = result
                .get("review")
                .and_then(|r| r.get("revision"))
                .and_then(Value::as_u64)
            {
                out.insert("revision".into(), json!(rev));
            }
        }
        _ => {}
    }
    if PLAN_TOOLS.contains(&tool) {
        if let Some(p) = plan_id(result.get("plan_id")).or_else(|| plan_id(args.get("plan_id"))) {
            out.insert("plan_id".into(), json!(p));
        }
    }
    if !out.contains_key("ir_node_id") {
        if let Some(node) = result
            .get("node_id")
            .and_then(Value::as_str)
            .filter(|n| ir.nodes.contains_key(*n))
        {
            out.insert("ir_node_id".into(), json!(node));
        }
    }
    finish(out)
}

/// An id a focus may carry: at most `max` characters from `[A-Za-z0-9._:-]` plus
/// `extra`, no part of it token-shaped.
fn focus_id(v: Option<&Value>, extra: &str, max: usize) -> Option<String> {
    let s = v?.as_str()?;
    let ok = !s.is_empty()
        && s.len() <= max
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-') || extra.contains(c)
        })
        && !s.split([':', '/', '@']).any(token_shaped);
    ok.then(|| s.to_string())
}

/// The focus a host sent with a host op, kept to the fields a focus has (ids from a
/// fixed character set, numbers, a workspace-relative path), each bounded.
pub fn sanitize_host(focus: Option<&Value>) -> Option<Value> {
    let src = focus?.as_object()?;
    let mut out = Map::new();
    // Facts ids name files (`rule:cursor:.cursor/rules/a+b.mdc`); IR ids hold `@`.
    for (key, extra) in [("facts_id", "/+@"), ("worker_id", ""), ("ir_node_id", "/@")] {
        if let Some(s) = focus_id(src.get(key), extra, 256) {
            out.insert(key.into(), json!(s));
        }
    }
    if let Some(p) = src
        .get("path")
        .and_then(Value::as_str)
        .and_then(workspace_relative)
    {
        out.insert("path".into(), json!(p));
    }
    for key in ["revision", "addr", "len", "pid", "tid"] {
        if let Some(n) = src.get(key).and_then(Value::as_u64) {
            out.insert(key.into(), json!(n));
        }
    }
    if let Some(addr) = out.get("addr").and_then(Value::as_u64) {
        out.insert("addr_hex".into(), json!(format!("0x{addr:x}")));
    }
    finish(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_focus_is_addresses_and_lengths_only() {
        let f = on_start("read_memory", &json!({ "addr": "0x7ffd0010", "len": 64 })).unwrap();
        assert_eq!(
            f,
            json!({ "addr": 0x7ffd0010u64, "addr_hex": "0x7ffd0010", "len": 64 })
        );
        let f = on_start("telescope", &json!({ "addr": 4096, "words": 8 })).unwrap();
        assert_eq!(f["len"], 64);
        // A symbol or expression has no address yet; the data never shows.
        assert_eq!(
            on_start("read_memory", &json!({ "addr": "$rsp+8", "len": 8 })),
            Some(json!({ "len": 8 }))
        );
        let f = on_start("write_memory", &json!({ "addr": 16, "data": "deadbeef" })).unwrap();
        assert!(!f.to_string().contains("deadbeef"), "{f}");
        assert_eq!(
            on_start("evaluate", &json!({ "expr": "*(u64*)0x10" })),
            None
        );
        assert_eq!(on_start("continue", &json!({})), None);
    }

    #[test]
    fn breakpoint_plans_are_focus() {
        let ir = IrGraph::new();
        assert_eq!(
            on_start("remove_breakpoint", &json!({ "plan_id": "plan:3" })),
            Some(json!({ "plan_id": "plan:3" }))
        );
        assert_eq!(
            on_start("remove_breakpoint", &json!({ "id": 7 })),
            Some(json!({ "breakpoint_id": 7 }))
        );
        let f = on_end(
            "remove_breakpoint",
            &json!({ "plan_id": "plan:3" }),
            &json!({ "plan_id": "plan:3", "spec_dropped": true, "removed": [7] }),
            &ir,
        );
        assert_eq!(f, Some(json!({ "plan_id": "plan:3" })));
        let f = on_end(
            "set_breakpoint",
            &json!({ "addr": "main" }),
            &json!({ "id": 2, "plan_id": "plan:12" }),
            &ir,
        )
        .unwrap();
        assert_eq!(f["plan_id"], "plan:12");
        assert_eq!(f["breakpoint_id"], 2);
        for bad in ["plan:", "plan:x", "3", "plan:1 ; rm", "PLAN:1"] {
            assert_eq!(
                on_start("remove_breakpoint", &json!({ "plan_id": bad })),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn end_focus_from_the_stop() {
        let ir = IrGraph::new();
        let fault = json!({ "stop_reason": {
            "kind": "signal", "signal": "SIGSEGV", "pc": 4198400, "tid": 77,
            "siginfo": { "signo": 11, "code": 1, "addr": 16 },
            "fault": { "code": 1, "addr": 16, "addr_hex": "0x10" },
        }});
        let f = on_end("continue", &json!({}), &fault, &ir).unwrap();
        assert_eq!(f["pc"], 4198400);
        assert_eq!(f["pc_hex"], "0x401000");
        assert_eq!(f["tid"], 77);
        assert_eq!(f["fault_addr"], 16);
        assert_eq!(f["fault_addr_hex"], "0x10");
        assert!(f.get("breakpoint_id").is_none());
        // A stop with nothing to point at, and a tool with no stop.
        assert_eq!(
            on_end(
                "continue",
                &json!({}),
                &json!({ "stop_reason": { "kind": "exited" } }),
                &ir
            ),
            None
        );
        assert_eq!(
            on_end("get_regs", &json!({}), &json!({ "rip": 1 }), &ir),
            None
        );
    }

    #[test]
    fn host_focus_keeps_only_focus_fields() {
        let fake = format!("sk-{}-{}", "live", "abcdef0123456789");
        let f = sanitize_host(Some(&json!({
            "path": "./src/../src/main.rs",
            "facts_id": "rule:cursor:.cursor/rules/a.mdc",
            "worker_id": "w-1",
            "revision": 3,
            "token": fake,
            "args": { "password": "hunter2" },
        })))
        .unwrap();
        assert_eq!(
            f,
            json!({
                "path": "src/main.rs",
                "facts_id": "rule:cursor:.cursor/rules/a.mdc",
                "worker_id": "w-1",
                "revision": 3,
            })
        );
        for p in [
            "/etc/passwd",
            "../outside",
            "a/../../b",
            "C:\\x",
            "\\\\server\\share",
        ] {
            assert_eq!(workspace_relative(p), None, "{p}");
            let f = sanitize_host(Some(&json!({ "path": p })));
            assert_eq!(f, None, "{p}");
        }
        assert_eq!(workspace_relative("src\\lib.rs"), Some("src/lib.rs".into()));
        assert_eq!(workspace_relative("."), Some(".".into()));
        assert_eq!(sanitize_host(Some(&json!("x"))), None);
    }
    #[test]
    fn host_focus_ids_paths_and_hidden_characters() {
        let fake = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let f = sanitize_host(Some(&json!({
            "facts_id": fake, "worker_id": "w\u{202e}evil", "path": "~/.ssh/id_rsa",
            "ir_node_id": "x".repeat(600), "addr": 1, "pid": 5, "extra": "dropped",
        })));
        assert_eq!(f, Some(json!({ "addr": 1, "addr_hex": "0x1", "pid": 5 })));
        for id in ["w-1/../../x", "w\u{202e}1", "<script>", "w 1", "w-1\n"] {
            assert_eq!(
                sanitize_host(Some(&json!({ "worker_id": id }))),
                None,
                "{id:?}"
            );
        }
        let kept = sanitize_host(Some(&json!({
            "worker_id": "w-debugger-1",
            "facts_id": "rule:cursor:.cursor/rules/a+b.mdc",
            "ir_node_id": "breakpoint:3@0x401000",
        })));
        assert_eq!(
            kept,
            Some(json!({
                "worker_id": "w-debugger-1",
                "facts_id": "rule:cursor:.cursor/rules/a+b.mdc",
                "ir_node_id": "breakpoint:3@0x401000",
            }))
        );
        let cases = [
            ("../etc/passwd", None),
            ("a/../../b", None),
            ("/abs", None),
            ("C:\\Windows\\x", None),
            ("\\\\srv\\share\\x", None),
            ("\\\\?\\C:\\x", None),
            ("c:x", None),
            ("..", None),
            ("~/.ssh/id_rsa", None),
            ("a\u{0}b", None),
            ("src/\u{202e}cod.rs", None),
            ("src\\main.c", Some("src/main.c")),
            ("a/./b//c", Some("a/b/c")),
            ("x/..", Some(".")),
            ("ünï/çødé.rs", Some("ünï/çødé.rs")),
        ];
        for (p, want) in cases {
            assert_eq!(workspace_relative(p).as_deref(), want, "{p:?}");
        }
    }
}
