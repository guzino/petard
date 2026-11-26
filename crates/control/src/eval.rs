// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 higher-level evaluate: registers + simple memory peeks.

use anyhow::{bail, Result};
use serde_json::{json, Value};

/// Evaluate a small expression against current regs (and optional memory reader).
///
/// Supported forms:
/// - `$rip` / `rip` / register names from get_regs
/// - integer literals (`42`, `0x401000`)
/// - `*(u8|u16|u32|u64)EXPR` dereference via `read_mem`
pub fn evaluate_expr(
    expr: &str,
    regs: &Value,
    mut read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
) -> Result<Value> {
    let expr = expr.trim();
    if expr.is_empty() {
        bail!("expression required");
    }

    if let Some(rest) = strip_prefix_ci(expr, "*(u8)") {
        let addr = eval_atom(rest.trim(), regs)?;
        let bytes = read_mem(addr, 1)?;
        return Ok(json!({
            "expr": expr,
            "kind": "deref_u8",
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "value": bytes[0],
            "value_hex": format!("0x{:02x}", bytes[0]),
        }));
    }
    if let Some(rest) = strip_prefix_ci(expr, "*(u16)") {
        let addr = eval_atom(rest.trim(), regs)?;
        let bytes = read_mem(addr, 2)?;
        let v = u16::from_ne_bytes([bytes[0], bytes[1]]);
        return Ok(json!({
            "expr": expr,
            "kind": "deref_u16",
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "value": v,
            "value_hex": format!("0x{v:x}"),
        }));
    }
    if let Some(rest) = strip_prefix_ci(expr, "*(u32)") {
        let addr = eval_atom(rest.trim(), regs)?;
        let bytes = read_mem(addr, 4)?;
        let v = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        return Ok(json!({
            "expr": expr,
            "kind": "deref_u32",
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "value": v,
            "value_hex": format!("0x{v:x}"),
        }));
    }
    if let Some(rest) = strip_prefix_ci(expr, "*(u64)") {
        let addr = eval_atom(rest.trim(), regs)?;
        let bytes = read_mem(addr, 8)?;
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&bytes);
        let v = u64::from_ne_bytes(arr);
        return Ok(json!({
            "expr": expr,
            "kind": "deref_u64",
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "value": v,
            "value_hex": format!("0x{v:x}"),
        }));
    }

    let v = eval_atom(expr, regs)?;
    Ok(json!({
        "expr": expr,
        "kind": "atom",
        "value": v,
        "value_hex": format!("0x{v:x}"),
    }))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn eval_atom(expr: &str, regs: &Value) -> Result<u64> {
    let expr = expr.trim().trim_start_matches('$');
    if expr.is_empty() {
        bail!("empty atom");
    }
    if let Some(obj) = regs.as_object() {
        if let Some(v) = obj.get(expr).and_then(|x| x.as_u64()) {
            return Ok(v);
        }
        // case-insensitive register match
        for (k, v) in obj {
            if k.eq_ignore_ascii_case(expr) {
                if let Some(n) = v.as_u64() {
                    return Ok(n);
                }
            }
        }
    }
    parse_int(expr)
}

fn parse_int(s: &str) -> Result<u64> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| anyhow::anyhow!("bad hex: {e}"))
    } else {
        s.parse::<u64>()
            .map_err(|e| anyhow::anyhow!("bad integer: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reg_and_deref() {
        let regs = json!({ "rip": 0x401000u64, "rax": 7u64 });
        let v = evaluate_expr("$rip", &regs, |_, _| Ok(vec![])).unwrap();
        assert_eq!(v["value"], 0x401000);
        let v = evaluate_expr("*(u8)0x1000", &regs, |addr, len| {
            assert_eq!(addr, 0x1000);
            assert_eq!(len, 1);
            Ok(vec![0xab])
        })
        .unwrap();
        assert_eq!(v["value"], 0xab);
    }
}
