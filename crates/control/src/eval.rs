// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 higher-level evaluate: registers, arithmetic, and memory dereferences.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

pub const MAX_EXPR_LEN: usize = 256;
pub const MAX_DEREFS: usize = 16;
const MAX_DEPTH: usize = 32;

/// Evaluate a small expression against current regs and a memory reader.
///
/// Grammar (C precedence, wrapping u64 arithmetic, little-endian loads):
/// - registers `$rip` / `rip` (case-insensitive), integers `42` / `0x401000`
/// - `a + b`, `a - b`, `a * b`, unary `-a`, parentheses
/// - `*expr` loads a u64; `*(u8|u16|u32|u64|ptr)expr` and `*(u32*)expr` pick the width
///
/// A dereference binds tighter than `+`/`-`: `*(u64)$rbp-8` is `(*(u64)$rbp) - 8`;
/// write `*(u64)($rbp-8)` to load from `rbp - 8`. At most [`MAX_DEREFS`] loads and
/// [`MAX_EXPR_LEN`] bytes per expression.
pub fn evaluate_expr(
    expr: &str,
    regs: &Value,
    read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
) -> Result<Value> {
    let expr = expr.trim();
    if expr.is_empty() {
        bail!("expression required");
    }
    if expr.len() > MAX_EXPR_LEN {
        bail!("expression longer than {MAX_EXPR_LEN} bytes");
    }
    let mut p = Parser {
        s: expr.as_bytes(),
        i: 0,
        regs,
        read_mem,
        derefs: 0,
        depth: 0,
    };
    let v = p.sum()?;
    p.ws();
    if p.i < p.s.len() {
        bail!("unexpected `{}` at offset {}", &expr[p.i..], p.i);
    }
    Ok(match v.origin {
        Origin::Atom => json!({
            "expr": expr,
            "kind": "atom",
            "value": v.v,
            "value_hex": format!("0x{:x}", v.v),
        }),
        Origin::Deref { addr, width } => json!({
            "expr": expr,
            "kind": format!("deref_u{}", width * 8),
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "value": v.v,
            "value_hex": format!("0x{:x}", v.v),
            "derefs": p.derefs,
        }),
        Origin::Compound => json!({
            "expr": expr,
            "kind": "expr",
            "value": v.v,
            "value_hex": format!("0x{:x}", v.v),
            "derefs": p.derefs,
        }),
    })
}

#[derive(Clone, Copy)]
enum Origin {
    Atom,
    Deref { addr: u64, width: usize },
    Compound,
}

#[derive(Clone, Copy)]
struct Val {
    v: u64,
    origin: Origin,
}

impl Val {
    fn compound(v: u64) -> Self {
        Self {
            v,
            origin: Origin::Compound,
        }
    }
}

struct Parser<'a, F> {
    s: &'a [u8],
    i: usize,
    regs: &'a Value,
    read_mem: F,
    derefs: usize,
    depth: usize,
}

impl<F: FnMut(u64, usize) -> Result<Vec<u8>>> Parser<'_, F> {
    fn ws(&mut self) {
        while self.s.get(self.i).is_some_and(u8::is_ascii_whitespace) {
            self.i += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            bail!("expression nested deeper than {MAX_DEPTH}");
        }
        Ok(())
    }

    fn sum(&mut self) -> Result<Val> {
        self.enter()?;
        let mut acc = self.product()?;
        loop {
            if self.eat(b'+') {
                let r = self.product()?;
                acc = Val::compound(acc.v.wrapping_add(r.v));
            } else if self.eat(b'-') {
                let r = self.product()?;
                acc = Val::compound(acc.v.wrapping_sub(r.v));
            } else {
                break;
            }
        }
        self.depth -= 1;
        Ok(acc)
    }

    fn product(&mut self) -> Result<Val> {
        let mut acc = self.unary()?;
        while self.eat(b'*') {
            let r = self.unary()?;
            acc = Val::compound(acc.v.wrapping_mul(r.v));
        }
        Ok(acc)
    }

    fn unary(&mut self) -> Result<Val> {
        self.enter()?;
        let out = if self.eat(b'*') {
            let width = self.cast()?.unwrap_or(8);
            let addr = self.unary()?.v;
            self.load(addr, width)?
        } else if self.eat(b'-') {
            Val::compound(self.unary()?.v.wrapping_neg())
        } else if self.eat(b'(') {
            let v = self.sum()?;
            if !self.eat(b')') {
                bail!("missing `)`");
            }
            v
        } else {
            self.atom()?
        };
        self.depth -= 1;
        Ok(out)
    }

    /// `(u8|u16|u32|u64|ptr[*])` right after `*`, or `None` when it is a plain parenthesis.
    fn cast(&mut self) -> Result<Option<usize>> {
        let save = self.i;
        if !self.eat(b'(') {
            return Ok(None);
        }
        self.ws();
        let start = self.i;
        while self.s.get(self.i).is_some_and(u8::is_ascii_alphanumeric) {
            self.i += 1;
        }
        let name = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
        let width = match name.to_ascii_lowercase().as_str() {
            "u8" => Some(1),
            "u16" => Some(2),
            "u32" => Some(4),
            "u64" | "ptr" => Some(8),
            _ => None,
        };
        if let Some(w) = width {
            self.eat(b'*');
            if self.eat(b')') {
                return Ok(Some(w));
            }
        }
        self.i = save;
        Ok(None)
    }

    fn load(&mut self, addr: u64, width: usize) -> Result<Val> {
        self.derefs += 1;
        if self.derefs > MAX_DEREFS {
            bail!("more than {MAX_DEREFS} dereferences");
        }
        let bytes = (self.read_mem)(addr, width)?;
        if bytes.len() < width {
            bail!("short read at 0x{addr:x}");
        }
        let mut arr = [0u8; 8];
        arr[..width].copy_from_slice(&bytes[..width]);
        Ok(Val {
            v: u64::from_le_bytes(arr),
            origin: Origin::Deref { addr, width },
        })
    }

    fn atom(&mut self) -> Result<Val> {
        self.ws();
        let dollar = self.s.get(self.i) == Some(&b'$');
        if dollar {
            self.i += 1;
        }
        let start = self.i;
        while self
            .s
            .get(self.i)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            self.i += 1;
        }
        let tok = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
        if tok.is_empty() {
            bail!("expected a register or integer at offset {start}");
        }
        let v = if tok.as_bytes()[0].is_ascii_digit() && !dollar {
            parse_int(tok)?
        } else {
            reg(self.regs, tok).ok_or_else(|| anyhow!("unknown register `{tok}`"))?
        };
        Ok(Val {
            v,
            origin: Origin::Atom,
        })
    }
}

fn reg(regs: &Value, name: &str) -> Option<u64> {
    let obj = regs.as_object()?;
    obj.get(name).and_then(Value::as_u64).or_else(|| {
        obj.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .and_then(|(_, v)| v.as_u64())
    })
}

fn parse_int(s: &str) -> Result<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| anyhow!("bad hex: {e}"))
    } else {
        s.parse::<u64>().map_err(|e| anyhow!("bad integer: {e}"))
    }
}

/// Breakpoint condition: `lhs OP rhs` with OP one of `== != <= >= < >` (unsigned u64
/// compare), or a single expression that is true when non-zero. Each side uses the
/// [`evaluate_expr`] grammar (registers, arithmetic, `*(u32)` loads).
pub fn eval_condition(
    cond: &str,
    regs: &Value,
    mut read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
) -> Result<bool> {
    let value = |expr: &str, read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>| -> Result<u64> {
        evaluate_expr(expr, regs, &mut *read)?["value"]
            .as_u64()
            .ok_or_else(|| anyhow!("`{expr}` has no integer value"))
    };
    match split_comparison(cond) {
        Some((lhs, op, rhs)) => {
            let l = value(lhs, &mut read_mem)?;
            let r = value(rhs, &mut read_mem)?;
            Ok(match op {
                "==" => l == r,
                "!=" => l != r,
                "<=" => l <= r,
                ">=" => l >= r,
                "<" => l < r,
                _ => l > r,
            })
        }
        None => Ok(value(cond, &mut read_mem)? != 0),
    }
}

/// Split at the first comparison operator outside parentheses.
fn split_comparison(cond: &str) -> Option<(&str, &'static str, &str)> {
    let b = cond.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if depth == 0 => {
                let two = cond.get(i..i + 2).unwrap_or("");
                for op in ["==", "!=", "<=", ">="] {
                    if two == op {
                        return Some((cond[..i].trim(), op, cond[i + 2..].trim()));
                    }
                }
                if b[i] == b'<' || b[i] == b'>' {
                    let op = if b[i] == b'<' { "<" } else { ">" };
                    return Some((cond[..i].trim(), op, cond[i + 1..].trim()));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn conditions_compare_registers_and_loads() {
        let regs = serde_json::json!({ "rdi": 3, "rsi": 0x1000 });
        let mem = |addr: u64, len: usize| -> anyhow::Result<Vec<u8>> {
            assert_eq!(addr, 0x1008);
            Ok(vec![7u8; len])
        };
        assert!(super::eval_condition("rdi == 3", &regs, mem).unwrap());
        assert!(!super::eval_condition("$rdi != 3", &regs, mem).unwrap());
        assert!(super::eval_condition("*(u8)(rsi + 8) > 6", &regs, mem).unwrap());
        assert!(super::eval_condition("(rdi - 3) <= 0", &regs, mem).unwrap());
        assert!(super::eval_condition("rdi", &regs, mem).unwrap());
        assert!(super::eval_condition("rdi = 3", &regs, mem).is_err());
    }

    use super::*;

    #[test]
    fn reg_and_deref() {
        let regs = json!({ "rip": 0x401000u64, "rax": 7u64 });
        let v = evaluate_expr("$rip", &regs, |_, _| Ok(vec![])).unwrap();
        assert_eq!(v["value"], 0x401000);
        assert_eq!(v["kind"], "atom");
        let v = evaluate_expr("*(u8)0x1000", &regs, |addr, len| {
            assert_eq!(addr, 0x1000);
            assert_eq!(len, 1);
            Ok(vec![0xab])
        })
        .unwrap();
        assert_eq!(v["value"], 0xab);
        assert_eq!(v["kind"], "deref_u8");
    }

    fn mem(addr: u64, len: usize) -> Result<Vec<u8>> {
        // 0x1000 -> 0x2000 -> 0x3000 -> 0x3000 (self-loop); 0x3008 holds 0xC3C3C3C3.
        let word: u64 = match addr {
            0x1000 => 0x2000,
            0x2000 => 0x3000,
            0x3000 => 0x3000,
            0x3008 => 0xC3C3_C3C3,
            0x0ff8 => 0x1122_3344_5566_7788,
            _ => bail!("unmapped 0x{addr:x}"),
        };
        Ok(word.to_le_bytes()[..len].to_vec())
    }

    #[test]
    fn arithmetic_nested_derefs_and_casts() {
        let regs = json!({ "rbp": 0x1000u64, "RSP": 0x0ff8u64 });
        let e = |s: &str| evaluate_expr(s, &regs, mem).unwrap();
        assert_eq!(e("$rbp + 0x10 * 2 - 1")["value"], 0x101f);
        assert_eq!(e("($rbp + 8) * 2")["value"], 0x2010);
        assert_eq!(e("rsp")["value"], 0x0ff8, "case-insensitive register");
        let chain = e("*(u64)*(u64)*$rbp");
        assert_eq!(
            (chain["value"].as_u64(), chain["derefs"].as_u64()),
            (Some(0x3000), Some(3))
        );
        assert_eq!(chain["kind"], "deref_u64");
        assert_eq!(chain["addr_hex"], "0x3000", "addr of the outermost load");
        assert_eq!(e("*(u32*)(*(u64)*$rbp + 8)")["value"], 0xC3C3_C3C3u64);
        assert_eq!(e("*(u16)($rbp - 8)")["value"], 0x7788);
        let c = e("*(u64)$rbp - 8");
        assert_eq!(
            (c["value"].as_u64(), c["kind"].as_str()),
            (Some(0x1ff8), Some("expr"))
        );
        assert_eq!(e("-1")["value"], u64::MAX);
    }

    #[test]
    fn errors_and_caps() {
        let regs = json!({ "rbp": 0x3000u64 });
        let err = |s: &str| format!("{:#}", evaluate_expr(s, &regs, mem).unwrap_err());
        assert!(err("$nope").contains("unknown register"));
        assert!(err("1 +").contains("expected"));
        assert!(err("(1").contains("missing"));
        assert!(err("1 2").contains("unexpected"));
        assert!(err("*0x5000").contains("unmapped"));
        assert!(err(&"*".repeat(17).add_rbp()).contains("dereferences"));
        assert!(err(&"(".repeat(40)).contains("deeper"));
        assert!(err(&"1+".repeat(200)).contains("longer"));
        assert!(
            evaluate_expr(&"*".repeat(16).add_rbp(), &regs, mem).is_ok(),
            "self-loop at cap"
        );
    }

    trait AddRbp {
        fn add_rbp(self) -> String;
    }

    impl AddRbp for String {
        fn add_rbp(self) -> String {
            self + "$rbp"
        }
    }
}
