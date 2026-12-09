// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 higher-level evaluate: registers, arithmetic, comparisons, logical operators
//! and memory dereferences.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

/// Cap on the bytes of an expression, whitespace not counted.
pub const MAX_EXPR_LEN: usize = 1024;
/// Cap on the raw text of an expression, whitespace included (#755). [`MAX_EXPR_LEN`]
/// ignores whitespace, so without this a padded condition could be megabytes; 64 KiB
/// leaves room for any realistic padding of a 1024-byte expression.
pub const MAX_EXPR_RAW_LEN: usize = 64 * 1024;

/// The text an expression is parsed, stored and echoed as: at most
/// [`MAX_EXPR_RAW_LEN`] raw bytes, leading and trailing whitespace dropped (Unicode
/// whitespace, as `str::trim`) and every other ASCII whitespace run collapsed to one
/// space. The grammar has no string literals, so this never changes what an expression
/// means (other whitespace inside stays, and stays an error); the result is at most
/// about twice [`MAX_EXPR_LEN`] once that cap holds.
pub fn normalize_expr(raw: &str) -> Result<String> {
    if raw.len() > MAX_EXPR_RAW_LEN {
        bail!(
            "expression is {} bytes, over the {MAX_EXPR_RAW_LEN}-byte limit on raw text \
             (whitespace included; at most {MAX_EXPR_LEN} bytes without whitespace)",
            raw.len()
        );
    }
    let mut out = String::with_capacity(raw.len().min(2 * MAX_EXPR_LEN + 1));
    for word in raw.trim().split_ascii_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    Ok(out)
}
/// Cap on the loads written in one expression. 32 keeps every condition the former
/// `lhs OP rhs` split accepted (16 loads per side) valid as one expression.
pub const MAX_DEREFS: usize = 32;
const MAX_DEPTH: usize = 32;

/// Evaluate a small expression against current regs and a memory reader.
///
/// Grammar (C precedence and left associativity, wrapping u64 arithmetic,
/// little-endian loads), loosest first:
/// - `a || b`, then `a && b`: logical, 0 or 1, short-circuit (the right side is
///   parsed but not evaluated, so its loads are not read, when the left decides)
/// - `a == b`, `a != b`, then `a < b`, `a <= b`, `a > b`, `a >= b`: 0 or 1, unsigned
///   64-bit compare (`-1 > 0` is 1, as for `u64` in C)
/// - `a + b`, `a - b`, then `a * b`
/// - unary `!a` (1 when `a` is 0, else 0), `-a`, `*a`, parentheses
/// - registers `$rip` / `rip` (case-insensitive), integers `42` / `0x401000`
/// - `*expr` loads a u64; `*(u8|u16|u32|u64|ptr)expr` and `*(u32*)expr` pick the width
///
/// As in C, `!` binds tighter than comparisons: `!rdi == 0` is `(!rdi) == 0`. A
/// dereference binds tighter than `+`/`-`: `*(u64)$rbp-8` is `(*(u64)$rbp) - 8`; write
/// `*(u64)($rbp-8)` to load from `rbp - 8`. At most [`MAX_DEREFS`] loads (counted as
/// written, skipped ones included) and [`MAX_EXPR_LEN`] bytes, whitespace not
/// counted, per expression; the raw text is capped at [`MAX_EXPR_RAW_LEN`] and parsed
/// and echoed (`expr`) in its [`normalize_expr`] form. Bitwise
/// `& | ^ ~`, shifts, `/`, `%` and `&symbol` are not supported and are named as such.
pub fn evaluate_expr(
    expr: &str,
    regs: &Value,
    read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
) -> Result<Value> {
    let expr = normalize_expr(expr)?;
    let expr = expr.as_str();
    if expr.is_empty() {
        bail!("expression required");
    }
    if expr.bytes().filter(|c| !c.is_ascii_whitespace()).count() > MAX_EXPR_LEN {
        bail!("expression longer than {MAX_EXPR_LEN} bytes");
    }
    let mut p = Parser {
        s: expr.as_bytes(),
        i: 0,
        regs,
        read_mem,
        loads: 0,
        derefs: 0,
        depth: 0,
        skip: 0,
        last_op: None,
    };
    let v = p.or()?;
    p.ws();
    if p.i < p.s.len() {
        p.unsupported()?;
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

    fn truth(b: bool) -> Self {
        Self::compound(u64::from(b))
    }
}

struct Parser<'a, F> {
    s: &'a [u8],
    i: usize,
    regs: &'a Value,
    read_mem: F,
    /// Loads written in the expression, skipped ones included (the [`MAX_DEREFS`] cap).
    loads: usize,
    /// Loads actually read.
    derefs: usize,
    depth: usize,
    /// Non-zero inside the right side of a short-circuited `&&` / `||`: parse only.
    skip: usize,
    /// The last binary or unary operator consumed, for "expected ... after `&&`".
    last_op: Option<&'static str>,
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

    fn rest(&mut self) -> &[u8] {
        self.ws();
        &self.s[self.i..]
    }

    /// Consume operator `op` unless it is followed by one of `not_before` (so `<` does
    /// not eat the first half of `<<` or `<=`).
    fn op(&mut self, op: &'static str, not_before: &[u8]) -> bool {
        let rest = self.rest();
        if !rest.starts_with(op.as_bytes()) {
            return false;
        }
        if rest.get(op.len()).is_some_and(|c| not_before.contains(c)) {
            return false;
        }
        self.i += op.len();
        self.last_op = Some(op);
        true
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

    /// Fail with a precise message when the input continues with an operator this
    /// grammar does not have (instead of a bare "unexpected" or "missing `)`").
    fn unsupported(&mut self) -> Result<()> {
        self.ws();
        let at = self.i;
        let rest = &self.s[at..];
        let msg = if rest.starts_with(b"<<") || rest.starts_with(b">>") {
            "shift operators are not supported"
        } else {
            match rest.first() {
                Some(b'&') => "bitwise `&` is not supported (use `&&` for logical and)",
                Some(b'|') => "bitwise `|` is not supported (use `||` for logical or)",
                Some(b'^') => "bitwise `^` is not supported",
                Some(b'/') => "division `/` is not supported",
                Some(b'%') => "remainder `%` is not supported",
                Some(b'=') => "`=` is not a comparison (use `==`)",
                _ => return Ok(()),
            }
        };
        bail!("{msg} at offset {at}")
    }

    fn or(&mut self) -> Result<Val> {
        self.enter()?;
        let mut acc = self.and()?;
        while self.op("||", &[]) {
            let decided = acc.v != 0;
            self.skip += usize::from(decided);
            let r = self.and();
            self.skip -= usize::from(decided);
            let r = r?;
            acc = Val::truth(decided || r.v != 0);
        }
        self.depth -= 1;
        Ok(acc)
    }

    fn and(&mut self) -> Result<Val> {
        let mut acc = self.equality()?;
        while self.op("&&", &[]) {
            let decided = acc.v == 0;
            self.skip += usize::from(decided);
            let r = self.equality();
            self.skip -= usize::from(decided);
            let r = r?;
            acc = Val::truth(!decided && r.v != 0);
        }
        Ok(acc)
    }

    fn equality(&mut self) -> Result<Val> {
        let mut acc = self.relational()?;
        loop {
            let eq = if self.op("==", &[]) {
                true
            } else if self.op("!=", &[]) {
                false
            } else {
                break;
            };
            let r = self.relational()?;
            acc = Val::truth((acc.v == r.v) == eq);
        }
        Ok(acc)
    }

    fn relational(&mut self) -> Result<Val> {
        let mut acc = self.sum()?;
        loop {
            // Two-character operators first; `<` and `>` never take half of `<<`/`>>`.
            let op = if self.op("<=", &[]) {
                "<="
            } else if self.op(">=", &[]) {
                ">="
            } else if self.op("<", b"<") {
                "<"
            } else if self.op(">", b">") {
                ">"
            } else {
                break;
            };
            let r = self.sum()?;
            // Unsigned 64-bit, like the arithmetic.
            acc = Val::truth(match op {
                "<=" => acc.v <= r.v,
                ">=" => acc.v >= r.v,
                "<" => acc.v < r.v,
                _ => acc.v > r.v,
            });
        }
        Ok(acc)
    }

    fn sum(&mut self) -> Result<Val> {
        let mut acc = self.product()?;
        loop {
            if self.op("+", &[]) {
                let r = self.product()?;
                acc = Val::compound(acc.v.wrapping_add(r.v));
            } else if self.op("-", &[]) {
                let r = self.product()?;
                acc = Val::compound(acc.v.wrapping_sub(r.v));
            } else {
                break;
            }
        }
        Ok(acc)
    }

    fn product(&mut self) -> Result<Val> {
        let mut acc = self.unary()?;
        while self.op("*", &[]) {
            let r = self.unary()?;
            acc = Val::compound(acc.v.wrapping_mul(r.v));
        }
        Ok(acc)
    }

    fn unary(&mut self) -> Result<Val> {
        self.enter()?;
        let out = if self.op("*", &[]) {
            let width = self.cast()?.unwrap_or(8);
            let addr = self.unary()?.v;
            self.load(addr, width)?
        } else if self.op("-", &[]) {
            Val::compound(self.unary()?.v.wrapping_neg())
        } else if self.op("!", b"=") {
            Val::truth(self.unary()?.v == 0)
        } else if self.eat(b'(') {
            self.last_op = Some("(");
            let v = self.or()?;
            if !self.eat(b')') {
                self.unsupported()?;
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
        self.loads += 1;
        if self.loads > MAX_DEREFS {
            bail!("more than {MAX_DEREFS} dereferences");
        }
        if self.skip > 0 {
            // Short-circuited: the load is never read.
            return Ok(Val::compound(0));
        }
        self.derefs += 1;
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
            match self.s.get(start) {
                Some(b'&') => bail!("address-of `&` is not supported at offset {start}"),
                Some(b'~') => bail!("bitwise `~` is not supported at offset {start}"),
                _ => {}
            }
            let after = self
                .last_op
                .map(|op| format!(" after `{op}`"))
                .unwrap_or_default();
            if start >= self.s.len() {
                bail!("expected a register or integer{after} at end of expression");
            }
            bail!("expected a register or integer{after} at offset {start}");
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

/// Breakpoint condition: an [`evaluate_expr`] expression, true when non-zero. It takes
/// the full grammar: comparisons (`== != < <= > >=`, unsigned u64), `&&`, `||`, `!`,
/// parentheses, arithmetic and `*(u32)` loads, e.g. `rdi > 5 && *(u8)rsi == 0`, where
/// the load is not read on calls with `rdi <= 5`.
pub fn eval_condition(
    cond: &str,
    regs: &Value,
    read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
) -> Result<bool> {
    let v = evaluate_expr(cond, regs, read_mem)?;
    let v = v["value"]
        .as_u64()
        .ok_or_else(|| anyhow!("`{cond}` has no integer value"))?;
    Ok(v != 0)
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
        assert!(super::eval_condition("rdi == 3 && *(u8)(rsi + 8) == 7", &regs, mem).unwrap());
        assert!(!super::eval_condition("rdi != 3 || !rsi", &regs, mem).unwrap());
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
        // The load cap, apart from nesting depth: 33 loads side by side.
        let loads = |n: usize| vec!["*$rbp"; n].join(" + ");
        assert!(err(&loads(33)).contains("more than 32 dereferences"));
        assert!(evaluate_expr(&loads(32), &regs, mem).is_ok(), "32 loads");
        assert!(err(&"(".repeat(40)).contains("deeper"));
        assert!(err(&"1+".repeat(600)).contains("longer"));
        assert!(
            evaluate_expr(&"*".repeat(16).add_rbp(), &regs, mem).is_ok(),
            "16 nested loads (self-loop)"
        );
    }

    /// Every row: expression, value. Covers C precedence and left associativity of
    /// `|| && == != < <= > >= + - *` and unary `! - *`.
    #[test]
    fn logical_and_comparison_precedence_table() {
        let regs = json!({ "rdi": 7u64, "rsi": 0u64, "rbp": 0x1000u64 });
        let rows: &[(&str, u64)] = &[
            ("rdi > 5 && rsi == 0", 1),
            ("rdi > 5 && rsi != 0", 0),
            ("rdi < 5 || rsi == 0", 1),
            ("rdi < 5 || rsi != 0", 0),
            // && binds tighter than ||.
            ("1 || 0 && 0", 1),
            ("(1 || 0) && 0", 0),
            ("0 && 0 || 1", 1),
            // Comparisons bind tighter than && and ||, arithmetic tighter than comparisons.
            ("rdi - 7 == rsi", 1),
            ("rdi == 3 + 4", 1),
            ("2 * 3 == 6 && 6 >= 2 * 3", 1),
            ("1 < 2 == 1", 1),
            // Relational binds tighter than equality: 1 == (2 < 3).
            ("1 == 2 < 3", 1),
            // Left associative: (3 > 2) > 1 is 1 > 1.
            ("3 > 2 > 1", 0),
            ("1 == 1 == 1", 1),
            ("5 - 2 - 1", 2),
            // Results are 0 or 1, usable in arithmetic.
            ("(rdi > 1) + (rdi > 2) + (rdi > 100)", 2),
            ("rdi && 9", 1),
            ("rsi || 0", 0),
            // Unary !, tighter than comparisons as in C.
            ("!rsi", 1),
            ("!rdi", 0),
            ("!!rdi", 1),
            ("!rdi == 0", 1),
            ("!(rdi == 0)", 1),
            ("!(rdi == 0) || rsi == 1", 1),
            ("-!rsi", u64::MAX),
            ("!-rdi", 0),
            // Unsigned 64-bit compare.
            ("-1 > 0", 1),
            ("0xffffffffffffffff >= rdi", 1),
            ("rdi <= 7 && rdi >= 7 && !(rdi < 7) && !(rdi > 7)", 1),
            // Loads inside logical expressions.
            ("*(u64)rbp == 0x2000 && *(u64)*(u64)rbp == 0x3000", 1),
            ("*(u16)($rbp - 8) != 0x7788", 0),
            ("  rdi>5&&rsi==0  ", 1),
        ];
        for (expr, want) in rows {
            let got = evaluate_expr(expr, &regs, mem).unwrap_or_else(|e| panic!("{expr}: {e:#}"));
            assert_eq!(got["value"].as_u64(), Some(*want), "{expr}: {got}");
        }
        let cmp = evaluate_expr("rdi > 5", &regs, mem).unwrap();
        assert_eq!(cmp["kind"], "expr", "{cmp}");
    }

    /// The right side of `&&` / `||` is not evaluated when the left decides: its loads
    /// are never read (here they would fail), yet it is still parsed and checked.
    #[test]
    fn short_circuit_skips_the_right_side() {
        let regs = json!({ "rdi": 0u64, "rsi": 1u64 });
        let reads = std::cell::RefCell::new(Vec::new());
        let mut never = |addr: u64, _len: usize| -> Result<Vec<u8>> {
            reads.borrow_mut().push(addr);
            bail!("unmapped 0x{addr:x}")
        };
        let e = |s: &str, read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>| {
            evaluate_expr(s, &regs, read)
        };
        for (expr, want) in [
            ("rdi != 0 && *(u64)rdi == 5", 0u64),
            ("rsi == 1 || *(u64)rdi == 5", 1),
            ("rdi && (*(u8)0x10 || *(u8)0x20)", 0),
            ("rsi || rdi && *(u64)0x30", 1),
            ("!(rdi && *(u64)rdi)", 1),
        ] {
            let v = e(expr, &mut never).unwrap_or_else(|err| panic!("{expr}: {err:#}"));
            assert_eq!(v["value"].as_u64(), Some(want), "{expr}: {v}");
            assert_eq!(v["derefs"], 0, "{expr}: {v}");
        }
        assert!(
            reads.borrow().is_empty(),
            "short-circuited loads were read: {:x?}",
            reads.borrow()
        );
        // Not short-circuited: the load runs and its error comes back.
        let err = e("rsi == 1 && *(u64)rdi == 5", &mut never).unwrap_err();
        assert!(format!("{err:#}").contains("unmapped 0x0"), "{err:#}");
        assert_eq!(*reads.borrow(), vec![0]);
        // The skipped side is still checked: an unknown register is an error.
        let err = e("rdi && $nope", &mut never).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown register `nope`"),
            "{err:#}"
        );
        // A condition takes the same short-circuit.
        assert!(!eval_condition("rdi > 5 && *(u64)rdi == 0", &regs, |a, _| {
            panic!("read 0x{a:x}")
        })
        .unwrap());
    }

    #[test]
    fn malformed_logical_expressions_name_the_problem() {
        let regs = json!({ "rdi": 1u64, "rsi": 2u64 });
        let err = |s: &str| format!("{:#}", evaluate_expr(s, &regs, mem).unwrap_err());
        let cases = [
            (
                "rdi &&",
                "expected a register or integer after `&&` at end of expression",
            ),
            (
                "rdi ||",
                "expected a register or integer after `||` at end of expression",
            ),
            (
                "!",
                "expected a register or integer after `!` at end of expression",
            ),
            (
                "rdi == ",
                "expected a register or integer after `==` at end of expression",
            ),
            (
                "rdi && || rsi",
                "expected a register or integer after `&&` at offset 7",
            ),
            (
                "rdi & rsi",
                "bitwise `&` is not supported (use `&&` for logical and) at offset 4",
            ),
            (
                "rdi | rsi",
                "bitwise `|` is not supported (use `||` for logical or) at offset 4",
            ),
            ("(rdi & 1) == 1", "bitwise `&` is not supported"),
            ("rdi ^ 1", "bitwise `^` is not supported"),
            ("rdi << 2", "shift operators are not supported"),
            ("rdi >> 2 == 0", "shift operators are not supported"),
            ("rdi / 2", "division `/` is not supported"),
            ("rdi % 2", "remainder `%` is not supported"),
            ("rdi = 1", "`=` is not a comparison (use `==`) at offset 4"),
            ("&rdi", "address-of `&` is not supported at offset 0"),
            ("~rdi", "bitwise `~` is not supported at offset 0"),
            ("(rdi == 1", "missing `)`"),
            ("rdi == 1)", "unexpected `)` at offset 8"),
            ("glob && rdi", "unknown register `glob`"),
        ];
        for (expr, want) in cases {
            let got = err(expr);
            assert!(got.contains(want), "{expr}: got {got:?}, want {want:?}");
        }
        // Several clauses fit the raised length cap.
        let long = vec!["rdi > 0"; 80].join(" && ");
        assert!(long.len() > 256, "{}", long.len());
        assert_eq!(evaluate_expr(&long, &regs, mem).unwrap()["value"], 1);
    }

    /// The load budget covers what the former `lhs OP rhs` split allowed: 16 loads on
    /// each side of a comparison. Whitespace padding does not count toward the length.
    #[test]
    fn conditions_keep_the_former_per_side_budgets() {
        let regs = json!({ "rcx": 0x3000u64, "rdi": 7u64 });
        let side = format!("{}rcx", "*".repeat(16));
        let cond = format!("{side} != {side}");
        assert!(!eval_condition(&cond, &regs, mem).unwrap(), "{cond}");
        let cond = format!("{side} == {side}");
        assert!(eval_condition(&cond, &regs, mem).unwrap(), "{cond}");
        let over = format!("{side} == *{side}");
        let err = format!("{:#}", eval_condition(&over, &regs, mem).unwrap_err());
        assert!(err.contains("more than 32 dereferences"), "{err}");
        // Skipped loads count too: the cap is a property of the text.
        let over = format!("0 && {side} == *{side}");
        assert!(eval_condition(&over, &regs, mem).is_err(), "{over}");
        let padded = format!("rdi{}== 7", " ".repeat(1100));
        assert!(eval_condition(&padded, &regs, mem).unwrap());
        let long = format!("rdi == {}", "0".repeat(1100));
        let err = format!("{:#}", eval_condition(&long, &regs, mem).unwrap_err());
        assert!(err.contains("longer than 1024 bytes"), "{err}");
    }

    /// The raw text is capped at 64 KiB, whitespace included, and parsed and echoed
    /// with whitespace runs collapsed (#755); padding under the cap still parses.
    #[test]
    fn raw_text_is_capped_and_echoed_normalized() {
        let regs = json!({ "rdi": 7u64 });
        let huge = format!("rdi{}== 7", " ".repeat(1 << 20));
        let err = format!("{:#}", evaluate_expr(&huge, &regs, mem).unwrap_err());
        assert!(err.contains("over the 65536-byte limit"), "{err}");
        assert!(err.len() < 256, "{err}");
        assert!(eval_condition(&huge, &regs, mem).is_err());
        let at_cap = format!("rdi{}== 7", " ".repeat(MAX_EXPR_RAW_LEN - 7));
        assert_eq!(at_cap.len(), MAX_EXPR_RAW_LEN);
        let v = evaluate_expr(&at_cap, &regs, mem).unwrap();
        assert_eq!(v["expr"], "rdi == 7");
        assert_eq!(v["value"], 1);
        assert!(evaluate_expr(&format!("{at_cap} "), &regs, mem).is_err());
        let v = evaluate_expr(" \t(rdi\n\n+\r\n1)\t*  2 ", &regs, mem).unwrap();
        assert_eq!(v["expr"], "(rdi + 1) * 2");
        assert_eq!(v["value"], 16);
        assert_eq!(normalize_expr(" a \t b\n").unwrap(), "a b");
        assert_eq!(normalize_expr(" \t ").unwrap(), "");
    }

    /// Unicode whitespace that `str::trim` strips (main trimmed with it) is still
    /// dropped at the edges; inside an expression it stays an error, as on main.
    const EDGE_WS: [&str; 7] = [
        "\u{a0}",
        "\u{2003}",
        "\u{b}",
        "\u{3000}",
        "\u{85}",
        "\u{2028}",
        "\u{a0} \u{2003}\t",
    ];

    #[test]
    fn unicode_whitespace_at_the_edges_is_trimmed() {
        let regs = json!({ "rdi": 7u64 });
        for ws in EDGE_WS {
            let e = format!("{ws}rdi{ws}");
            let v = evaluate_expr(&e, &regs, mem).unwrap_or_else(|e| panic!("{ws:?}: {e:#}"));
            assert_eq!(v["expr"], "rdi", "{ws:?}");
            assert_eq!(v["value"], 7, "{ws:?}");
            let cond = format!("{ws}rdi == 7{ws}");
            assert_eq!(normalize_expr(&cond).unwrap(), "rdi == 7", "{ws:?}");
            assert!(eval_condition(&cond, &regs, mem).unwrap(), "{ws:?}");
            assert_eq!(normalize_expr(ws).unwrap(), "", "{ws:?}");
            let inner = format!("rdi{}+ 1", ws.trim_end_matches([' ', '\t']));
            assert!(evaluate_expr(&inner, &regs, mem).is_err(), "{ws:?}");
        }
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
