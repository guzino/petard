// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 higher-level evaluate: registers, globals by symbol name, arithmetic,
//! comparisons, logical operators and memory dereferences.
//!
//! An expression is compiled once ([`compile`]): parsed, its registers named and its
//! symbols resolved to addresses. The compiled form ([`CompiledExpr`]) is then evaluated
//! against registers and a memory reader, as often as needed, without looking anything
//! up again: a breakpoint condition is compiled when it is planted and only evaluated at
//! each hit.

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
/// space, except inside the string literals of `thread_name == "..."` and
/// `caller("...")` (#458), which are kept as written. So this never changes what an
/// expression means (other whitespace inside stays, and stays an error); the result is
/// at most about twice [`MAX_EXPR_LEN`] once that cap holds.
pub fn normalize_expr(raw: &str) -> Result<String> {
    if raw.len() > MAX_EXPR_RAW_LEN {
        bail!(
            "expression is {} bytes, over the {MAX_EXPR_RAW_LEN}-byte limit on raw text \
             (whitespace included; at most {MAX_EXPR_LEN} bytes without whitespace)",
            raw.len()
        );
    }
    let mut out = String::with_capacity(raw.len().min(2 * MAX_EXPR_LEN + 1));
    // Outside literals: words joined by one space. A literal (with `\"` and `\\`
    // escapes) is copied whole into the word it starts in.
    let mut quoted = false;
    let mut escaped = false;
    let mut gap = false;
    // Inside a backticked name (`` `a"b` ``) a `"` starts no literal.
    let mut ticked = false;
    for c in raw.trim().chars() {
        if quoted {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
        } else if c.is_ascii_whitespace() {
            gap = true;
        } else {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
            if c == '`' {
                ticked = !ticked;
            }
            quoted = c == '"' && !ticked;
        }
    }
    Ok(out)
}

/// The longest thread name: `/proc/<pid>/task/<tid>/comm` holds at most 15 bytes.
pub const MAX_THREAD_NAME: usize = 15;
/// `caller("sym")` looks this many frames above frame 0 by default, and at most
/// [`MAX_CALLER_FRAMES`].
pub const DEFAULT_CALLER_FRAMES: usize = 8;
pub const MAX_CALLER_FRAMES: usize = 32;

/// The hitting thread, for the atoms that are not registers or memory (#458): `tid`,
/// `thread_name` and `caller()`. Each callback runs only when evaluation reaches its
/// atom (`&&` / `||` short-circuit), so a `caller()` after a false `&&` side costs no
/// unwind.
pub struct CondCtx<'a> {
    /// The thread id.
    pub tid: u64,
    /// Its name (`comm`).
    pub thread_name: &'a mut dyn FnMut() -> Result<String>,
    /// The return addresses of frames 1..=n of its stack (fewer when the unwind ends).
    pub caller_pcs: &'a mut dyn FnMut(usize) -> Result<Vec<u64>>,
}
/// Cap on the loads written in one expression. 32 keeps every condition the former
/// `lhs OP rhs` split accepted (16 loads per side) valid as one expression.
pub const MAX_DEREFS: usize = 32;
const MAX_DEPTH: usize = 32;

/// What a symbol name resolves to, from the ELF symbol tables of the live modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymInfo {
    /// Runtime address: the link-time address plus the module's load bias.
    pub addr: u64,
    /// `st_size`: the width a data symbol is loaded at.
    pub size: u64,
    /// A function (or PLT stub, perf map entry): its value is its address.
    pub func: bool,
    /// File name of the module defining it (`libc.so.6`), for the result.
    pub module: Option<String>,
}

/// Looks up a symbol for an expression: `(module, name)` from `name` or `module!name`.
/// `Ok(None)` when nothing defines it; an error when the name cannot be used (ambiguous
/// across modules, thread-local, module not loaded).
pub type Lookup<'a> = &'a mut dyn FnMut(Option<&str>, &str) -> Result<Option<SymInfo>>;

/// The module a [`Lookup`] is asked for when `caller("file.c:12")` names a source line
/// (#458): the lookup answers with the sized function holding that line. No other
/// symbol of an expression is looked up as a `file:line`.
pub const FILE_LINE_MODULE: &str = "\0file:line";

/// A [`Lookup`] that knows no symbols.
pub fn no_symbols(_module: Option<&str>, _name: &str) -> Result<Option<SymInfo>> {
    Ok(None)
}

/// Evaluate a small expression against current regs, symbols and a memory reader:
/// [`compile`] then [`CompiledExpr::eval`].
///
/// Grammar (C precedence and left associativity, wrapping u64 arithmetic,
/// little-endian loads), loosest first:
/// - `a || b`, then `a && b`: logical, 0 or 1, short-circuit (the right side is
///   compiled but not evaluated, so its loads are not read, when the left decides)
/// - `a == b`, `a != b`, then `a < b`, `a <= b`, `a > b`, `a >= b`: 0 or 1, unsigned
///   64-bit compare (`-1 > 0` is 1, as for `u64` in C)
/// - `a + b`, `a - b`, then `a * b`
/// - unary `!a` (1 when `a` is 0, else 0), `-a`, `*a`, `&symbol`, parentheses
/// - registers `$rip` / `rip` (case-insensitive), integers `42` / `0x401000`
/// - symbols `name`, `module!name`, `` `quoted name` ``: a data symbol of 1, 2, 4 or 8
///   bytes is loaded at that width (C semantics: a pointer global's value is the
///   pointer), a function is its address; `&name` is any symbol's address
/// - `*expr` loads a u64; `*(u8|u16|u32|u64|ptr)expr` and `*(u32*)expr` pick the width
/// - thread atoms (#458), evaluated through a [`CondCtx`]: `tid` / `$tid` (the thread
///   id), `thread_name == "name"` / `!= "name"` (its comm; the only place, with
///   `caller`, a string literal is allowed), and `caller("function"[, n])`: 1 when the
///   function (a name, `module!name` or a `file:line` in it, resolved at compile time)
///   holds one of the return addresses of frames 1..=n (default
///   [`DEFAULT_CALLER_FRAMES`], at most [`MAX_CALLER_FRAMES`]); one unwind per
///   evaluation, skipped when `&&` / `||` short-circuits it
///
/// Registers win over symbols of the same name, and so do `tid`, `thread_name` and
/// `caller(`; `$name` is always a register (or `$tid`) and a backticked name always a
/// symbol. As in C, `!` binds tighter than comparisons:
/// `!rdi == 0` is `(!rdi) == 0`. A dereference binds tighter than `+`/`-`:
/// `*(u64)$rbp-8` is `(*(u64)$rbp) - 8`; write `*(u64)($rbp-8)` to load from
/// `rbp - 8`. At most [`MAX_DEREFS`] loads (counted as written, skipped ones and
/// symbol loads included) and [`MAX_EXPR_LEN`] bytes, whitespace not counted, per
/// expression; the raw text is capped at [`MAX_EXPR_RAW_LEN`] and parsed and echoed
/// (`expr`) in its [`normalize_expr`] form. Bitwise `& | ^ ~`, shifts, `/` and `%` are
/// not supported and are named as such.
pub fn evaluate_expr(
    expr: &str,
    regs: &Value,
    lookup: Lookup<'_>,
    read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
) -> Result<Value> {
    compile_in(expr, regs, lookup, true)?.eval(regs, read_mem)
}

/// Breakpoint condition: an [`evaluate_expr`] expression, true when non-zero. It takes
/// the full grammar: comparisons (`== != < <= > >=`, unsigned u64), `&&`, `||`, `!`,
/// parentheses, arithmetic, symbols and `*(u32)` loads, e.g. `rdi > 5 && *(u8)rsi == 0`,
/// where the load is not read on calls with `rdi <= 5`. Breakpoints compile theirs once
/// and call [`CompiledExpr::holds`] at each hit.
#[cfg(test)]
pub fn eval_condition(
    cond: &str,
    regs: &Value,
    lookup: Lookup<'_>,
    read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
) -> Result<bool> {
    compile(cond, regs, lookup)?.holds(regs, read_mem)
}

/// Parse `expr` (in its [`normalize_expr`] form), name its registers from the keys of
/// `regs` and resolve every symbol it names through `lookup`, short-circuited sides
/// included: a name that does not resolve is an error now, not at evaluation.
pub fn compile(expr: &str, regs: &Value, lookup: Lookup<'_>) -> Result<CompiledExpr> {
    compile_in(expr, regs, lookup, false)
}

/// [`compile`]; `threadless`: no thread will be there to evaluate it (the HTTP route), so
/// a `caller()` function nothing resolves says that `caller()` needs a thread.
fn compile_in(
    expr: &str,
    regs: &Value,
    lookup: Lookup<'_>,
    threadless: bool,
) -> Result<CompiledExpr> {
    let text = normalize_expr(expr)?;
    if text.is_empty() {
        bail!("expression required");
    }
    if text.bytes().filter(|c| !c.is_ascii_whitespace()).count() > MAX_EXPR_LEN {
        bail!("expression longer than {MAX_EXPR_LEN} bytes");
    }
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
        regs,
        lookup,
        syms: Vec::new(),
        loads: 0,
        depth: 0,
        last_op: None,
        threadless,
    };
    let root = p.or()?;
    p.ws();
    if p.i < p.s.len() {
        p.unsupported()?;
        bail!("unexpected `{}` at offset {}", &text[p.i..], p.i);
    }
    let syms = p.syms;
    Ok(CompiledExpr { text, root, syms })
}

/// An expression with its registers named and its symbols bound to addresses: evaluated
/// without any lookup. Addresses are those of the modules mapped when it was compiled;
/// compile it again after an exec, or once a library it names is loaded again.
#[derive(Debug, Clone)]
pub struct CompiledExpr {
    text: String,
    root: Node,
    syms: Vec<Bound>,
}

/// A symbol named in an expression, as written, and what it resolved to.
#[derive(Debug, Clone)]
struct Bound {
    written: String,
    info: SymInfo,
}

#[derive(Debug, Clone, Copy)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
enum Node {
    Int(u64),
    /// The key of the register in the register object.
    Reg(String),
    /// `&sym` or a function symbol: the address of `syms[i]`.
    Addr(usize),
    /// A data symbol: `width` bytes at the address of `syms[i]`.
    SymLoad(usize, usize),
    Load(usize, Box<Node>),
    Neg(Box<Node>),
    Not(Box<Node>),
    /// One precedence level of left-associative binary operators.
    Bin(Box<Node>, Vec<(BinOp, Node)>),
    /// `a && b && ...` (`and`) or `a || b || ...`: 0 or 1, short-circuit.
    Logic(bool, Vec<Node>),
    /// `tid` / `$tid`: the hitting thread's id (#458).
    Tid,
    /// `thread_name == "name"` (`true`) or `!=` (`false`).
    ThreadName(bool, String),
    /// `caller("sym", n)`: whether `syms[i]`'s function is among frames 1..=n.
    Caller(usize, usize),
}

impl CompiledExpr {
    /// The normalized text, as parsed, stored and echoed.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Evaluate against `regs` and `read_mem`: `{expr, kind, value, value_hex, ...}`.
    /// `tid`, `thread_name` and `caller()` are errors here: see [`Self::eval_in`].
    pub fn eval(
        &self,
        regs: &Value,
        read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
    ) -> Result<Value> {
        self.eval_with(regs, read_mem, None)
    }

    /// [`Self::eval`] on the thread `ctx` describes (#458).
    pub fn eval_in(
        &self,
        regs: &Value,
        read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
        ctx: &mut CondCtx<'_>,
    ) -> Result<Value> {
        self.eval_with(regs, read_mem, Some(ctx))
    }

    fn eval_with(
        &self,
        regs: &Value,
        read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
        ctx: Option<&mut CondCtx<'_>>,
    ) -> Result<Value> {
        let mut ev = Eval {
            regs,
            read_mem,
            syms: &self.syms,
            derefs: 0,
            ctx,
        };
        let v = ev.eval(&self.root)?;
        let expr = self.text.as_str();
        let mut out = match v.origin {
            Origin::Atom => json!({ "expr": expr, "kind": "atom" }),
            Origin::Deref { addr, width } => json!({
                "expr": expr,
                "kind": format!("deref_u{}", width * 8),
                "addr": addr,
                "addr_hex": format!("0x{addr:x}"),
            }),
            Origin::Symbol { sym, loaded } => {
                let b = &self.syms[sym];
                let mut o = json!({
                    "expr": expr,
                    "kind": if loaded { "symbol" } else { "symbol_addr" },
                    "symbol": b.written,
                    "addr": b.info.addr,
                    "addr_hex": format!("0x{:x}", b.info.addr),
                    "size": b.info.size,
                });
                if let Some(m) = &b.info.module {
                    o["module"] = json!(m);
                }
                o
            }
            Origin::Compound => json!({ "expr": expr, "kind": "expr" }),
        };
        out["value"] = json!(v.v);
        out["value_hex"] = json!(format!("0x{:x}", v.v));
        if !matches!(v.origin, Origin::Atom) {
            out["derefs"] = json!(ev.derefs);
        }
        if let Some(syms) = self.symbols_json() {
            out["symbols"] = syms;
        }
        Ok(out)
    }

    /// `[{symbol, kind, addr, addr_hex, size, module}]`: each symbol it names (as
    /// written) and what it was bound to, or `None` when it names none.
    pub fn symbols_json(&self) -> Option<Value> {
        if self.syms.is_empty() {
            return None;
        }
        let rows = self
            .syms
            .iter()
            .map(|b| {
                let mut o = json!({
                    "symbol": b.written,
                    "kind": if b.info.func { "function" } else { "data" },
                    "addr": b.info.addr,
                    "addr_hex": format!("0x{:x}", b.info.addr),
                    "size": b.info.size,
                });
                if let Some(m) = &b.info.module {
                    o["module"] = json!(m);
                }
                o
            })
            .collect();
        Some(rows)
    }

    /// As a condition: whether it is non-zero.
    #[cfg(test)]
    pub fn holds(
        &self,
        regs: &Value,
        read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
    ) -> Result<bool> {
        self.holds_with(regs, read_mem, None)
    }

    /// As a breakpoint condition on the hitting thread `ctx` (#458): whether it is
    /// non-zero.
    pub fn holds_in(
        &self,
        regs: &Value,
        read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
        ctx: &mut CondCtx<'_>,
    ) -> Result<bool> {
        self.holds_with(regs, read_mem, Some(ctx))
    }

    fn holds_with(
        &self,
        regs: &Value,
        read_mem: impl FnMut(u64, usize) -> Result<Vec<u8>>,
        ctx: Option<&mut CondCtx<'_>>,
    ) -> Result<bool> {
        let mut ev = Eval {
            regs,
            read_mem,
            syms: &self.syms,
            derefs: 0,
            ctx,
        };
        Ok(ev.eval(&self.root)?.v != 0)
    }
}

#[derive(Clone, Copy)]
enum Origin {
    Atom,
    Deref {
        addr: u64,
        width: usize,
    },
    /// A lone symbol: its value (`loaded`) or its address.
    Symbol {
        sym: usize,
        loaded: bool,
    },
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

struct Eval<'a, 'c, F> {
    regs: &'a Value,
    read_mem: F,
    syms: &'a [Bound],
    /// Loads actually read.
    derefs: usize,
    /// The hitting thread, for `tid`, `thread_name` and `caller()`.
    ctx: Option<&'a mut CondCtx<'c>>,
}

impl<'c, F: FnMut(u64, usize) -> Result<Vec<u8>>> Eval<'_, 'c, F> {
    fn ctx(&mut self, atom: &str) -> Result<&mut CondCtx<'c>> {
        match self.ctx.as_deref_mut() {
            Some(c) => Ok(c),
            None => {
                bail!("`{atom}` needs a thread: it works in breakpoint conditions and evaluate")
            }
        }
    }

    fn eval(&mut self, n: &Node) -> Result<Val> {
        Ok(match n {
            Node::Int(v) => Val {
                v: *v,
                origin: Origin::Atom,
            },
            Node::Reg(name) => Val {
                v: reg(self.regs, name).ok_or_else(|| anyhow!("no register `{name}`"))?,
                origin: Origin::Atom,
            },
            Node::Addr(i) => Val {
                v: self.syms[*i].info.addr,
                origin: Origin::Symbol {
                    sym: *i,
                    loaded: false,
                },
            },
            Node::SymLoad(i, width) => {
                let v = self.load(self.syms[*i].info.addr, *width)?;
                Val {
                    v,
                    origin: Origin::Symbol {
                        sym: *i,
                        loaded: true,
                    },
                }
            }
            Node::Load(width, addr) => {
                let addr = self.eval(addr)?.v;
                Val {
                    v: self.load(addr, *width)?,
                    origin: Origin::Deref {
                        addr,
                        width: *width,
                    },
                }
            }
            Node::Neg(a) => Val::compound(self.eval(a)?.v.wrapping_neg()),
            Node::Not(a) => Val::truth(self.eval(a)?.v == 0),
            Node::Bin(first, rest) => {
                let mut acc = self.eval(first)?.v;
                for (op, n) in rest {
                    let r = self.eval(n)?.v;
                    acc = match op {
                        BinOp::Add => acc.wrapping_add(r),
                        BinOp::Sub => acc.wrapping_sub(r),
                        BinOp::Mul => acc.wrapping_mul(r),
                        // Unsigned 64-bit, like the arithmetic.
                        BinOp::Eq => u64::from(acc == r),
                        BinOp::Ne => u64::from(acc != r),
                        BinOp::Lt => u64::from(acc < r),
                        BinOp::Le => u64::from(acc <= r),
                        BinOp::Gt => u64::from(acc > r),
                        BinOp::Ge => u64::from(acc >= r),
                    };
                }
                Val::compound(acc)
            }
            Node::Logic(and, items) => {
                // Short-circuit: the sides after the deciding one are never evaluated,
                // so their loads are not read.
                let mut acc = *and;
                for n in items {
                    if self.eval(n)?.v != 0 {
                        if !*and {
                            acc = true;
                            break;
                        }
                    } else if *and {
                        acc = false;
                        break;
                    }
                }
                Val::truth(acc)
            }
            Node::Tid => Val {
                v: self.ctx("tid")?.tid,
                origin: Origin::Atom,
            },
            Node::ThreadName(eq, want) => {
                let name = (self.ctx("thread_name")?.thread_name)()?;
                Val::truth((name == *want) == *eq)
            }
            Node::Caller(i, n) => {
                let (start, size) = (self.syms[*i].info.addr, self.syms[*i].info.size);
                let pcs = (self.ctx("caller")?.caller_pcs)(*n)?;
                // A return address follows the call: the call is at pc - 1, which stays
                // in the caller even after a call that ends it (noreturn).
                Val::truth(
                    pcs.iter()
                        .any(|pc| pc.wrapping_sub(1).wrapping_sub(start) < size),
                )
            }
        })
    }

    fn load(&mut self, addr: u64, width: usize) -> Result<u64> {
        self.derefs += 1;
        let bytes = (self.read_mem)(addr, width)?;
        if bytes.len() < width {
            bail!("short read at 0x{addr:x}");
        }
        let mut arr = [0u8; 8];
        arr[..width].copy_from_slice(&bytes[..width]);
        Ok(u64::from_le_bytes(arr))
    }
}

struct Parser<'a, 'l> {
    s: &'a [u8],
    i: usize,
    regs: &'a Value,
    lookup: Lookup<'l>,
    syms: Vec<Bound>,
    /// Loads written in the expression, skipped ones included (the [`MAX_DEREFS`] cap).
    loads: usize,
    depth: usize,
    /// The last binary or unary operator consumed, for "expected ... after `&&`".
    last_op: Option<&'static str>,
    /// See [`compile_in`].
    threadless: bool,
}

/// A character that starts an identifier (a register or a symbol).
fn ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

impl Parser<'_, '_> {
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

    fn or(&mut self) -> Result<Node> {
        self.enter()?;
        let mut items = vec![self.and()?];
        while self.op("||", &[]) {
            items.push(self.and()?);
        }
        self.depth -= 1;
        Ok(logic(false, items))
    }

    fn and(&mut self) -> Result<Node> {
        let mut items = vec![self.equality()?];
        while self.op("&&", &[]) {
            items.push(self.equality()?);
        }
        Ok(logic(true, items))
    }

    fn equality(&mut self) -> Result<Node> {
        let first = self.relational()?;
        let mut rest = Vec::new();
        loop {
            let op = if self.op("==", &[]) {
                BinOp::Eq
            } else if self.op("!=", &[]) {
                BinOp::Ne
            } else {
                break;
            };
            rest.push((op, self.relational()?));
        }
        Ok(bin(first, rest))
    }

    fn relational(&mut self) -> Result<Node> {
        let first = self.sum()?;
        let mut rest = Vec::new();
        loop {
            // Two-character operators first; `<` and `>` never take half of `<<`/`>>`.
            let op = if self.op("<=", &[]) {
                BinOp::Le
            } else if self.op(">=", &[]) {
                BinOp::Ge
            } else if self.op("<", b"<") {
                BinOp::Lt
            } else if self.op(">", b">") {
                BinOp::Gt
            } else {
                break;
            };
            rest.push((op, self.sum()?));
        }
        Ok(bin(first, rest))
    }

    fn sum(&mut self) -> Result<Node> {
        let first = self.product()?;
        let mut rest = Vec::new();
        loop {
            let op = if self.op("+", &[]) {
                BinOp::Add
            } else if self.op("-", &[]) {
                BinOp::Sub
            } else {
                break;
            };
            rest.push((op, self.product()?));
        }
        Ok(bin(first, rest))
    }

    fn product(&mut self) -> Result<Node> {
        let first = self.unary()?;
        let mut rest = Vec::new();
        while self.op("*", &[]) {
            rest.push((BinOp::Mul, self.unary()?));
        }
        Ok(bin(first, rest))
    }

    fn unary(&mut self) -> Result<Node> {
        self.enter()?;
        let out = if self.op("*", &[]) {
            let width = self.cast()?.unwrap_or(8);
            let addr = self.unary()?;
            self.count_load()?;
            Node::Load(width, Box::new(addr))
        } else if self.op("-", &[]) {
            Node::Neg(Box::new(self.unary()?))
        } else if self.op("!", b"=") {
            Node::Not(Box::new(self.unary()?))
        } else if self.op("&", b"&") {
            self.address_of()?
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

    /// `&name` (after the `&`): the address of a symbol, whatever its kind or size.
    fn address_of(&mut self) -> Result<Node> {
        self.ws();
        let start = self.i;
        let c = self.s.get(start).copied();
        if !c.is_some_and(|c| ident_start(c) || c == b'`') {
            bail!("address-of `&` takes a symbol name (`&name`, `&module!name`) at offset {start}");
        }
        let (module, name, quoted) = self.symbol_name()?;
        let written = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
        if module.is_none() && !quoted && reg_key(self.regs, &name).is_some() {
            bail!(
                "`&{written}`: `{written}` is a register, and `&` takes a symbol name; \
                 write `&`{written}`` for a symbol of that name"
            );
        }
        let written = written.to_string();
        let i = self.bind(module.as_deref(), &name, &written)?;
        Ok(Node::Addr(i))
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

    fn count_load(&mut self) -> Result<()> {
        self.loads += 1;
        if self.loads > MAX_DEREFS {
            bail!("more than {MAX_DEREFS} dereferences");
        }
        Ok(())
    }

    /// One part of a symbol name: `` `anything but a backtick` `` or an identifier,
    /// which may hold `::` (C++, Rust) and `.` (Go `runtime.allgs`, `name.isra.0`).
    /// Returns the name and whether it was quoted.
    fn name_part(&mut self) -> Result<(String, bool)> {
        let start = self.i;
        if self.s.get(start) == Some(&b'`') {
            let body = start + 1;
            let Some(len) = self.s[body..].iter().position(|&c| c == b'`') else {
                bail!("unterminated backtick name at offset {start}");
            };
            if len == 0 {
                bail!("empty backtick name at offset {start}");
            }
            self.i = body + len + 1;
            let name = std::str::from_utf8(&self.s[body..body + len])
                .map_err(|_| anyhow!("backtick name at offset {start} is not UTF-8"))?;
            return Ok((name.to_string(), true));
        }
        while let Some(&c) = self.s.get(self.i) {
            let next = self.s.get(self.i + 1).copied();
            if ident_char(c) {
                self.i += 1;
            } else if c == b'.' {
                // A run of dots belongs to the name only when a name character follows
                // it (Go `type..eq.T`); `g4..` ends at `g4`.
                let run = self.s[self.i..].iter().take_while(|&&d| d == b'.').count();
                if !self.s.get(self.i + run).copied().is_some_and(ident_char) {
                    break;
                }
                self.i += run;
            } else if c == b':' && next == Some(b':') {
                if !self.s.get(self.i + 2).is_some_and(|&n| ident_start(n)) {
                    break;
                }
                self.i += 2;
            } else {
                break;
            }
        }
        let name = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
        Ok((name.to_string(), false))
    }

    /// `name`, `module!name`, either part backticked: `(module, name, quoted)`.
    /// `!` is a module separator only right after a name and before another one (not
    /// `!=`), where the C grammar has no `!`.
    fn symbol_name(&mut self) -> Result<(Option<String>, String, bool)> {
        let (first, quoted) = self.name_part()?;
        let next = self.s.get(self.i + 1).copied();
        if self.s.get(self.i) == Some(&b'!') && next.is_some_and(|c| ident_start(c) || c == b'`') {
            self.i += 1;
            let (name, quoted) = self.name_part()?;
            return Ok((Some(first), self.file_qualified(name, quoted)?, quoted));
        }
        let name = self.file_qualified(first, quoted)?;
        Ok((None, name, quoted))
    }

    /// `file.c:name` (#881), as symbol lookups write a file-qualified name: `name` read
    /// so far is the file when it holds a `.` and one `:` (not `::`) follows, then a name.
    /// The grammar has no other single `:`, so this takes nothing else.
    fn file_qualified(&mut self, name: String, quoted: bool) -> Result<String> {
        let colon = self.s.get(self.i) == Some(&b':');
        let next = self.s.get(self.i + 1).copied();
        if quoted || !colon || !name.contains('.') || next == Some(b':') {
            return Ok(name);
        }
        if !next.is_some_and(|c| ident_start(c) || c == b'`') {
            return Ok(name);
        }
        self.i += 1;
        let (rest, _) = self.name_part()?;
        Ok(format!("{name}:{rest}"))
    }

    /// Resolve `module!name` (written as `written`) once per expression: its index in
    /// `syms`.
    fn bind(&mut self, module: Option<&str>, name: &str, written: &str) -> Result<usize> {
        if let Some(i) = self.syms.iter().position(|b| b.written == written) {
            return Ok(i);
        }
        let info = (self.lookup)(module, name)
            .map_err(|e| anyhow!("symbol `{written}`: {e:#}"))?
            .ok_or_else(|| match module {
                Some(_) => anyhow!("unknown symbol `{written}`"),
                None => anyhow!("unknown register or symbol `{written}`"),
            })?;
        self.syms.push(Bound {
            written: written.to_string(),
            info,
        });
        Ok(self.syms.len() - 1)
    }

    fn atom(&mut self) -> Result<Node> {
        self.ws();
        let start = self.i;
        let first = self.s.get(start).copied();
        if first == Some(b'$') {
            // `$name` is always a register.
            self.i += 1;
            while self.s.get(self.i).copied().is_some_and(ident_char) {
                self.i += 1;
            }
            let tok = std::str::from_utf8(&self.s[start + 1..self.i]).unwrap_or("");
            if tok.is_empty() {
                bail!("expected a register name after `$` at offset {start}");
            }
            if let Some(key) = reg_key(self.regs, tok) {
                return Ok(Node::Reg(key));
            }
            if tok == "tid" {
                return Ok(Node::Tid);
            }
            bail!("unknown register `{tok}`");
        }
        if first.is_some_and(|c| c.is_ascii_digit()) {
            while self.s.get(self.i).copied().is_some_and(ident_char) {
                self.i += 1;
            }
            let tok = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
            return Ok(Node::Int(parse_int(tok)?));
        }
        if first.is_some_and(|c| ident_start(c) || c == b'`') {
            let (module, name, quoted) = self.symbol_name()?;
            if module.is_none() && !quoted {
                // Registers win over symbols of the same name.
                if let Some(key) = reg_key(self.regs, &name) {
                    return Ok(Node::Reg(key));
                }
                // The thread atoms (#458) win too; `` `tid` `` is a symbol of that name.
                match name.as_str() {
                    "tid" => return Ok(Node::Tid),
                    "thread_name" => return self.thread_name(),
                    "caller" => {
                        // `peek` skips whitespace: put it back for the symbol `caller`.
                        let end = self.i;
                        if self.peek() == Some(b'(') {
                            return self.caller();
                        }
                        self.i = end;
                    }
                    _ => {}
                }
            }
            let written = std::str::from_utf8(&self.s[start..self.i])
                .unwrap_or("")
                .to_string();
            let i = self.bind(module.as_deref(), &name, &written)?;
            let info = &self.syms[i].info;
            if info.func {
                return Ok(Node::Addr(i));
            }
            return match info.size {
                1 | 2 | 4 | 8 => {
                    let width = info.size as usize;
                    self.count_load()?;
                    Ok(Node::SymLoad(i, width))
                }
                0 => bail!(
                    "`{written}` has no size in the symbol table, so it cannot be loaded; \
                     use `&{written}` for its address"
                ),
                n => bail!(
                    "`{written}` is {n} bytes, not a 1, 2, 4 or 8-byte value; use \
                     `&{written}` for its address, or type_layout to read its fields"
                ),
            };
        }
        if first == Some(b'~') {
            bail!("bitwise `~` is not supported at offset {start}");
        }
        if first == Some(b'"') {
            bail!(
                "a string literal at offset {start}: strings are only for \
                 `thread_name == \"name\"` (or `!=`) and `caller(\"function\")`"
            );
        }
        let after = self
            .last_op
            .map(|op| format!(" after `{op}`"))
            .unwrap_or_default();
        if start >= self.s.len() {
            bail!("expected a register, symbol or integer{after} at end of expression");
        }
        bail!("expected a register, symbol or integer{after} at offset {start}");
    }
}

impl Parser<'_, '_> {
    /// `"..."` with `\"` and `\\` escapes, for `thread_name` and `caller()`.
    fn string(&mut self, what: &str) -> Result<String> {
        self.ws();
        let start = self.i;
        if self.s.get(start) != Some(&b'"') {
            bail!("{what} takes a string literal (\"...\") at offset {start}");
        }
        let mut out = Vec::new();
        let mut i = start + 1;
        loop {
            match self.s.get(i) {
                None => bail!("unterminated string literal at offset {start}"),
                Some(b'"') => break,
                Some(b'\\') => match self.s.get(i + 1) {
                    Some(&c @ (b'"' | b'\\')) => {
                        out.push(c);
                        i += 2;
                    }
                    _ => bail!(
                        "unknown escape in the string literal at offset {i}: only \\\" and \\\\"
                    ),
                },
                Some(&c) => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        self.i = i + 1;
        String::from_utf8(out).map_err(|_| anyhow!("string literal at offset {start} is not UTF-8"))
    }

    /// `thread_name == "name"` or `!=` (after `thread_name`): the only comparison a
    /// string takes.
    fn thread_name(&mut self) -> Result<Node> {
        let eq = if self.op("==", &[]) {
            true
        } else if self.op("!=", &[]) {
            false
        } else {
            let at = self.i;
            bail!("`thread_name` takes `== \"name\"` or `!= \"name\"` at offset {at}");
        };
        let name = self.string("`thread_name ==`")?;
        if name.len() > MAX_THREAD_NAME {
            bail!(
                "thread name \"{name}\" is {} bytes: Linux thread names (comm) are at most \
                 {MAX_THREAD_NAME}, so it never matches",
                name.len()
            );
        }
        Ok(Node::ThreadName(eq, name))
    }

    /// `caller("function")` or `caller("function", n)` (after `caller`): the function,
    /// a symbol name, `module!name` or a `file:line` in it, is resolved now.
    fn caller(&mut self) -> Result<Node> {
        self.eat(b'(');
        let at = self.i;
        let target = self.string("`caller(`")?;
        let n = if self.eat(b',') {
            self.ws();
            let start = self.i;
            while self.s.get(self.i).copied().is_some_and(ident_char) {
                self.i += 1;
            }
            let tok = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
            let n = parse_int(tok).map_err(|e| {
                // As written, up to the `)` or `,` after it (`-1`, `"3"`).
                let rest = &self.s[start..];
                let end = rest
                    .iter()
                    .position(|&c| c == b')' || c == b',')
                    .unwrap_or(rest.len());
                let arg = String::from_utf8_lossy(&rest[..end]);
                anyhow!("caller(): frame count `{}`: {e}", arg.trim())
            })?;
            if n == 0 || n > MAX_CALLER_FRAMES as u64 {
                bail!("caller(): frame count {n} is out of range: 1 to {MAX_CALLER_FRAMES}");
            }
            n as usize
        } else {
            DEFAULT_CALLER_FRAMES
        };
        if !self.eat(b')') {
            bail!("caller(): missing `)` at offset {}", self.i);
        }
        let (module, name) = if crate::symbols::split_file_line(&target).is_some() {
            (Some(FILE_LINE_MODULE), target.as_str())
        } else {
            match target.split_once('!') {
                Some((m, n)) if !m.is_empty() && !n.is_empty() => (Some(m), n),
                _ => (None, target.as_str()),
            }
        };
        // The argument as written, its escapes back: `caller("rec\"")`.
        let shown = format!("caller({target:?})");
        let info = (self.lookup)(module, name)
            .map_err(|e| anyhow!("{shown}: {e:#}"))?
            .ok_or_else(|| {
                if self.threadless {
                    anyhow!(
                        "`caller` needs a thread: it works in breakpoint conditions and evaluate"
                    )
                } else {
                    anyhow!("{shown}: unknown function at offset {at}")
                }
            })?;
        if !info.func {
            bail!("{shown}: {target:?} is data, not a function");
        }
        if info.size == 0 {
            bail!("{shown}: {target:?} has no size in the symbol table, so its range is unknown");
        }
        let written = shown;
        let i = match self.syms.iter().position(|b| b.written == written) {
            Some(i) => i,
            None => {
                self.syms.push(Bound { written, info });
                self.syms.len() - 1
            }
        };
        Ok(Node::Caller(i, n))
    }
}

fn logic(and: bool, mut items: Vec<Node>) -> Node {
    if items.len() == 1 {
        items.remove(0)
    } else {
        Node::Logic(and, items)
    }
}

fn bin(first: Node, rest: Vec<(BinOp, Node)>) -> Node {
    if rest.is_empty() {
        first
    } else {
        Node::Bin(Box::new(first), rest)
    }
}

/// The key of register `name` in `regs`: exact, else case-insensitive.
fn reg_key(regs: &Value, name: &str) -> Option<String> {
    let obj = regs.as_object()?;
    if obj.get(name).is_some_and(Value::is_u64) {
        return Some(name.to_string());
    }
    obj.iter()
        .find(|(k, v)| k.eq_ignore_ascii_case(name) && v.is_u64())
        .map(|(k, _)| k.clone())
}

fn reg(regs: &Value, key: &str) -> Option<u64> {
    regs.get(key).and_then(Value::as_u64)
}

fn parse_int(s: &str) -> Result<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| anyhow!("bad hex: {e}"))
    } else {
        s.parse::<u64>().map_err(|e| anyhow!("bad integer: {e}"))
    }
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
        assert!(super::eval_condition("rdi == 3", &regs, &mut no_symbols, mem).unwrap());
        assert!(!super::eval_condition("$rdi != 3", &regs, &mut no_symbols, mem).unwrap());
        assert!(super::eval_condition("*(u8)(rsi + 8) > 6", &regs, &mut no_symbols, mem).unwrap());
        assert!(super::eval_condition("(rdi - 3) <= 0", &regs, &mut no_symbols, mem).unwrap());
        assert!(super::eval_condition("rdi", &regs, &mut no_symbols, mem).unwrap());
        assert!(super::eval_condition("rdi = 3", &regs, &mut no_symbols, mem).is_err());
        assert!(super::eval_condition(
            "rdi == 3 && *(u8)(rsi + 8) == 7",
            &regs,
            &mut no_symbols,
            mem
        )
        .unwrap());
        assert!(!super::eval_condition("rdi != 3 || !rsi", &regs, &mut no_symbols, mem).unwrap());
    }

    use super::*;

    #[test]
    fn reg_and_deref() {
        let regs = json!({ "rip": 0x401000u64, "rax": 7u64 });
        let v = evaluate_expr("$rip", &regs, &mut no_symbols, |_, _| Ok(vec![])).unwrap();
        assert_eq!(v["value"], 0x401000);
        assert_eq!(v["kind"], "atom");
        let v = evaluate_expr("*(u8)0x1000", &regs, &mut no_symbols, |addr, len| {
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
        let e = |s: &str| evaluate_expr(s, &regs, &mut no_symbols, mem).unwrap();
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
        let err = |s: &str| {
            format!(
                "{:#}",
                evaluate_expr(s, &regs, &mut no_symbols, mem).unwrap_err()
            )
        };
        assert!(err("$nope").contains("unknown register"));
        assert!(err("1 +").contains("expected"));
        assert!(err("(1").contains("missing"));
        assert!(err("1 2").contains("unexpected"));
        assert!(err("*0x5000").contains("unmapped"));
        // The load cap, apart from nesting depth: 33 loads side by side.
        let loads = |n: usize| vec!["*$rbp"; n].join(" + ");
        assert!(err(&loads(33)).contains("more than 32 dereferences"));
        assert!(
            evaluate_expr(&loads(32), &regs, &mut no_symbols, mem).is_ok(),
            "32 loads"
        );
        assert!(err(&"(".repeat(40)).contains("deeper"));
        assert!(err(&"1+".repeat(600)).contains("longer"));
        assert!(
            evaluate_expr(&"*".repeat(16).add_rbp(), &regs, &mut no_symbols, mem).is_ok(),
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
            let got = evaluate_expr(expr, &regs, &mut no_symbols, mem)
                .unwrap_or_else(|e| panic!("{expr}: {e:#}"));
            assert_eq!(got["value"].as_u64(), Some(*want), "{expr}: {got}");
        }
        let cmp = evaluate_expr("rdi > 5", &regs, &mut no_symbols, mem).unwrap();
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
            evaluate_expr(s, &regs, &mut no_symbols, read)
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
        assert!(!eval_condition(
            "rdi > 5 && *(u64)rdi == 0",
            &regs,
            &mut no_symbols,
            |a, _| { panic!("read 0x{a:x}") }
        )
        .unwrap());
    }

    #[test]
    fn malformed_logical_expressions_name_the_problem() {
        let regs = json!({ "rdi": 1u64, "rsi": 2u64 });
        let err = |s: &str| {
            format!(
                "{:#}",
                evaluate_expr(s, &regs, &mut no_symbols, mem).unwrap_err()
            )
        };
        let cases = [
            (
                "rdi &&",
                "expected a register, symbol or integer after `&&` at end of expression",
            ),
            (
                "rdi ||",
                "expected a register, symbol or integer after `||` at end of expression",
            ),
            (
                "!",
                "expected a register, symbol or integer after `!` at end of expression",
            ),
            (
                "rdi == ",
                "expected a register, symbol or integer after `==` at end of expression",
            ),
            (
                "rdi && || rsi",
                "expected a register, symbol or integer after `&&` at offset 7",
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
            ("&rdi", "`rdi` is a register, and `&` takes a symbol name"),
            ("&(rdi)", "address-of `&` takes a symbol name"),
            ("&1", "address-of `&` takes a symbol name"),
            ("~rdi", "bitwise `~` is not supported at offset 0"),
            ("(rdi == 1", "missing `)`"),
            ("rdi == 1)", "unexpected `)` at offset 8"),
            ("glob && rdi", "unknown register or symbol `glob`"),
        ];
        for (expr, want) in cases {
            let got = err(expr);
            assert!(got.contains(want), "{expr}: got {got:?}, want {want:?}");
        }
        // Several clauses fit the raised length cap.
        let long = vec!["rdi > 0"; 80].join(" && ");
        assert!(long.len() > 256, "{}", long.len());
        assert_eq!(
            evaluate_expr(&long, &regs, &mut no_symbols, mem).unwrap()["value"],
            1
        );
    }

    /// The load budget covers what the former `lhs OP rhs` split allowed: 16 loads on
    /// each side of a comparison. Whitespace padding does not count toward the length.
    #[test]
    fn conditions_keep_the_former_per_side_budgets() {
        let regs = json!({ "rcx": 0x3000u64, "rdi": 7u64 });
        let side = format!("{}rcx", "*".repeat(16));
        let cond = format!("{side} != {side}");
        assert!(
            !eval_condition(&cond, &regs, &mut no_symbols, mem).unwrap(),
            "{cond}"
        );
        let cond = format!("{side} == {side}");
        assert!(
            eval_condition(&cond, &regs, &mut no_symbols, mem).unwrap(),
            "{cond}"
        );
        let over = format!("{side} == *{side}");
        let err = format!(
            "{:#}",
            eval_condition(&over, &regs, &mut no_symbols, mem).unwrap_err()
        );
        assert!(err.contains("more than 32 dereferences"), "{err}");
        // Skipped loads count too: the cap is a property of the text.
        let over = format!("0 && {side} == *{side}");
        assert!(
            eval_condition(&over, &regs, &mut no_symbols, mem).is_err(),
            "{over}"
        );
        let padded = format!("rdi{}== 7", " ".repeat(1100));
        assert!(eval_condition(&padded, &regs, &mut no_symbols, mem).unwrap());
        let long = format!("rdi == {}", "0".repeat(1100));
        let err = format!(
            "{:#}",
            eval_condition(&long, &regs, &mut no_symbols, mem).unwrap_err()
        );
        assert!(err.contains("longer than 1024 bytes"), "{err}");
    }

    /// The raw text is capped at 64 KiB, whitespace included, and parsed and echoed
    /// with whitespace runs collapsed (#755); padding under the cap still parses.
    #[test]
    fn raw_text_is_capped_and_echoed_normalized() {
        let regs = json!({ "rdi": 7u64 });
        let huge = format!("rdi{}== 7", " ".repeat(1 << 20));
        let err = format!(
            "{:#}",
            evaluate_expr(&huge, &regs, &mut no_symbols, mem).unwrap_err()
        );
        assert!(err.contains("over the 65536-byte limit"), "{err}");
        assert!(err.len() < 256, "{err}");
        assert!(eval_condition(&huge, &regs, &mut no_symbols, mem).is_err());
        let at_cap = format!("rdi{}== 7", " ".repeat(MAX_EXPR_RAW_LEN - 7));
        assert_eq!(at_cap.len(), MAX_EXPR_RAW_LEN);
        let v = evaluate_expr(&at_cap, &regs, &mut no_symbols, mem).unwrap();
        assert_eq!(v["expr"], "rdi == 7");
        assert_eq!(v["value"], 1);
        assert!(evaluate_expr(&format!("{at_cap} "), &regs, &mut no_symbols, mem).is_err());
        let v = evaluate_expr(" \t(rdi\n\n+\r\n1)\t*  2 ", &regs, &mut no_symbols, mem).unwrap();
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
            let v = evaluate_expr(&e, &regs, &mut no_symbols, mem)
                .unwrap_or_else(|e| panic!("{ws:?}: {e:#}"));
            assert_eq!(v["expr"], "rdi", "{ws:?}");
            assert_eq!(v["value"], 7, "{ws:?}");
            let cond = format!("{ws}rdi == 7{ws}");
            assert_eq!(normalize_expr(&cond).unwrap(), "rdi == 7", "{ws:?}");
            assert!(
                eval_condition(&cond, &regs, &mut no_symbols, mem).unwrap(),
                "{ws:?}"
            );
            assert_eq!(normalize_expr(ws).unwrap(), "", "{ws:?}");
            let inner = format!("rdi{}+ 1", ws.trim_end_matches([' ', '\t']));
            assert!(
                evaluate_expr(&inner, &regs, &mut no_symbols, mem).is_err(),
                "{ws:?}"
            );
        }
    }

    /// Symbols of a fake program: `g8` (u64 0x2000 at 0x1000), `g4`, `g2`, `g1` (the
    /// low bytes of the same word), `big` (40 bytes), `sized0`, function `main`,
    /// `ns::count` and `runtime.allgs`, plus `environ` only in `libc.so.6`.
    fn syms(module: Option<&str>, name: &str) -> Result<Option<SymInfo>> {
        let data = |addr, size| SymInfo {
            addr,
            size,
            func: false,
            module: Some("prog".into()),
        };
        Ok(Some(match (module, name) {
            (Some("libc.so.6"), "environ") => SymInfo {
                addr: 0x3008,
                size: 8,
                func: false,
                module: Some("libc.so.6".into()),
            },
            (Some("libc.so.6"), _) => return Ok(None),
            (Some("nope.so"), _) => bail!("module nope.so is not loaded"),
            (Some(FILE_LINE_MODULE), "f.c:3") => SymInfo {
                addr: 0x401000,
                size: 30,
                func: true,
                module: Some("prog".into()),
            },
            (Some(FILE_LINE_MODULE), _) => return Ok(None),
            (_, "caller") => data(0x1000, 8),
            (_, "g8" | "rip" | "operator+" | "f.c:g8") => data(0x1000, 8),
            (_, "g4") => data(0x1000, 4),
            (_, "g2") => data(0x1000, 2),
            (_, "g1") => data(0x1000, 1),
            (_, "big") => data(0x2000, 40),
            (_, "sized0") => data(0x2000, 0),
            (_, "ns::count" | "runtime.allgs" | "type..eq.T") => data(0x3008, 8),
            (_, "tlsvar") => bail!("`tlsvar` is thread-local"),
            (_, "dup") => bail!("dup is defined in 2 modules: a.so!dup, b.so!dup"),
            (_, "main") => SymInfo {
                addr: 0x401000,
                size: 30,
                func: true,
                module: Some("prog".into()),
            },
            _ => return Ok(None),
        }))
    }

    fn sym_eval(expr: &str) -> Result<Value> {
        let regs = json!({ "rip": 0x401000u64, "rdi": 7u64 });
        evaluate_expr(expr, &regs, &mut syms, mem)
    }

    #[test]
    fn symbols_load_at_their_size_and_amp_gives_the_address() {
        let v = |e: &str| {
            sym_eval(e)
                .unwrap_or_else(|err| panic!("{e}: {err:#}"))
                .get("value")
                .and_then(Value::as_u64)
                .unwrap()
        };
        assert_eq!(v("g8"), 0x2000, "pointer global: its value, as in C");
        assert_eq!(v("g4"), 0x2000);
        assert_eq!(v("g2"), 0x2000);
        assert_eq!(v("g1"), 0x00);
        assert_eq!(v("&g8"), 0x1000);
        assert_eq!(v("&big"), 0x2000, "& takes any size");
        assert_eq!(v("main"), 0x401000, "a function is its address");
        assert_eq!(v("&main"), 0x401000);
        assert_eq!(
            v("*(u64)(g8 + 0x1000)"),
            0x3000,
            "a field through the pointer"
        );
        assert_eq!(v("*(u32)(g8+0x1008)"), 0xC3C3_C3C3);
        assert_eq!(v("*g8 == 0x3000 && g8 == 0x2000"), 1);
        assert_eq!(v("libc.so.6!environ"), 0xC3C3_C3C3);
        assert_eq!(v("&libc.so.6!environ"), 0x3008);
        assert_eq!(v("ns::count"), 0xC3C3_C3C3);
        assert_eq!(v("runtime.allgs"), 0xC3C3_C3C3);
        assert_eq!(v("type..eq.T"), 0xC3C3_C3C3);
        // `file.c:name`, as the resolver suggests for a name several units define (#881).
        assert_eq!(v("&f.c:g8"), 0x1000);
        assert_eq!(v("f.c:g8+1"), 0x2001);
        assert_eq!(v("&prog!f.c:g8"), 0x1000);
        assert_eq!(v("`operator+`"), 0x2000, "backticks quote any name");
        // Registers win; `$` forces a register, backticks a symbol.
        assert_eq!(v("rip"), 0x401000);
        assert_eq!(v("$rip"), 0x401000);
        assert_eq!(v("`rip`"), 0x2000);
        assert_eq!(v("&`rip`"), 0x1000);
        assert_eq!(v("rdi!=7"), 0, "`!=` after a name is no module separator");
        assert_eq!(v("!g1"), 1);
    }

    #[test]
    fn symbol_results_name_the_symbol() {
        let g = sym_eval("g8").unwrap();
        assert_eq!(g["kind"], "symbol", "{g}");
        assert_eq!(g["symbol"], "g8", "{g}");
        assert_eq!(g["addr_hex"], "0x1000", "{g}");
        assert_eq!(g["size"], 8, "{g}");
        assert_eq!(g["module"], "prog", "{g}");
        assert_eq!(g["value_hex"], "0x2000", "{g}");
        assert_eq!(g["derefs"], 1, "{g}");
        let a = sym_eval("&g8").unwrap();
        assert_eq!(a["kind"], "symbol_addr", "{a}");
        assert_eq!(a["derefs"], 0, "{a}");
        let c = sym_eval("g8 + 1 > main && libc.so.6!environ").unwrap();
        assert_eq!(c["kind"], "expr", "{c}");
        let names: Vec<&str> = c["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["symbol"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["g8", "main", "libc.so.6!environ"], "{c}");
        assert_eq!(c["symbols"][1]["kind"], "function", "{c}");
        assert_eq!(c["symbols"][2]["module"], "libc.so.6", "{c}");
        assert!(sym_eval("rdi + 1").unwrap().get("symbols").is_none());
    }

    #[test]
    fn unusable_symbols_are_refused_at_compile_time() {
        let err = |e: &str| format!("{:#}", sym_eval(e).unwrap_err());
        let cases = [
            ("nosuch", "unknown register or symbol `nosuch`"),
            ("rdi > 1 && x", "unknown register or symbol `x`"),
            ("libc.so.6!nosuch", "unknown symbol `libc.so.6!nosuch`"),
            (
                "nope.so!x",
                "symbol `nope.so!x`: module nope.so is not loaded",
            ),
            (
                "big",
                "`big` is 40 bytes, not a 1, 2, 4 or 8-byte value; use `&big`",
            ),
            ("big", "type_layout"),
            ("sized0", "use `&sized0`"),
            ("tlsvar", "thread-local"),
            ("dup + 1", "defined in 2 modules"),
            ("$g8", "unknown register `g8`"),
            ("&$rdi", "address-of `&` takes a symbol name"),
            ("&rdi", "`rdi` is a register"),
            ("`unterminated", "unterminated backtick name at offset 0"),
            ("``", "empty backtick name"),
            ("g8 & 1", "bitwise `&` is not supported"),
            ("g4..", "unexpected `..` at offset 2"),
            ("g4.", "unexpected `.` at offset 2"),
        ];
        for (expr, want) in cases {
            let got = err(expr);
            assert!(got.contains(want), "{expr}: got {got:?}, want {want:?}");
        }
    }

    /// A short-circuited side's symbol loads are not read, but every symbol is still
    /// resolved when compiling: a name that does not resolve fails even there.
    #[test]
    fn short_circuit_skips_symbol_loads_but_not_their_resolution() {
        let regs = json!({ "rdi": 0u64 });
        let reads = std::cell::RefCell::new(Vec::new());
        let read = |a: u64, l: usize| -> Result<Vec<u8>> {
            reads.borrow_mut().push(a);
            mem(a, l)
        };
        let c = compile(
            "rdi != 0 && g8 == 5 || !(rdi && *(u64)g8)",
            &regs,
            &mut syms,
        )
        .unwrap();
        let v = c.eval(&regs, read).unwrap();
        assert_eq!(v["value"], 1, "{v}");
        assert_eq!(v["derefs"], 0, "{v}");
        assert!(reads.borrow().is_empty(), "{:x?}", reads.borrow());
        assert!(c.symbols_json().is_some());
        // Taken: read once, at the symbol's address.
        assert!(compile("rdi == 0 && g8 == 0x2000", &regs, &mut syms)
            .unwrap()
            .holds(&regs, read)
            .unwrap());
        assert_eq!(*reads.borrow(), vec![0x1000]);
        for skipped in ["rdi && nosuch", "1 || big", "0 && nope.so!x", "1 || &$rdi"] {
            assert!(
                compile(skipped, &regs, &mut syms).is_err(),
                "{skipped} compiled"
            );
        }
        // Symbol loads count toward the load cap as written.
        let many = vec!["g8"; 33].join(" + ");
        let err = format!("{:#}", compile(&many, &regs, &mut syms).unwrap_err());
        assert!(err.contains("more than 32 dereferences"), "{err}");
        assert!(compile(&vec!["&g8"; 40].join(" + "), &regs, &mut syms).is_ok());
    }

    /// Compiling looks each name up once; evaluating looks nothing up.
    #[test]
    fn compiled_expressions_do_not_look_symbols_up_again() {
        let regs = json!({ "rdi": 1u64 });
        let mut calls = Vec::new();
        let mut lookup = |m: Option<&str>, n: &str| {
            calls.push(format!("{}!{n}", m.unwrap_or("")));
            syms(m, n)
        };
        let c = compile("g8 == 0x2000 && g8 && &g8 && rdi", &regs, &mut lookup).unwrap();
        assert_eq!(calls, ["!g8"], "one lookup per name");
        for _ in 0..3 {
            assert!(c.holds(&regs, mem).unwrap());
        }
        assert_eq!(c.text(), "g8 == 0x2000 && g8 && &g8 && rdi");
        // A program without symbols: the same text, the names unknown.
        let err = compile("g8 == 0", &regs, &mut no_symbols).unwrap_err();
        assert!(format!("{err:#}").contains("unknown register or symbol `g8`"));
    }

    /// `cond` on thread 42 named `name`, whose return addresses are `pcs`: the result
    /// and how many unwinds (`caller_pcs` calls) it took.
    fn on_thread(cond: &str, name: &str, pcs: &[u64]) -> Result<(bool, usize)> {
        let regs = json!({ "rdi": 7u64, "rcx": 0u64 });
        let c = compile(cond, &regs, &mut syms)?;
        let mut unwinds = 0;
        let mut thread_name = || -> Result<String> { Ok(name.to_string()) };
        let mut caller_pcs = |n: usize| -> Result<Vec<u64>> {
            unwinds += 1;
            Ok(pcs.iter().copied().take(n).collect())
        };
        let mut ctx = CondCtx {
            tid: 42,
            thread_name: &mut thread_name,
            caller_pcs: &mut caller_pcs,
        };
        let holds = c.holds_in(&regs, mem, &mut ctx)?;
        Ok((holds, unwinds))
    }

    /// `main` is 0x401000..0x40101e in [`syms`]: a return address just past a call in
    /// it is inside, one just past its end (a noreturn call at its last byte) too.
    #[test]
    fn thread_atoms_tid_thread_name_and_caller() {
        let in_main = [0x500000, 0x401010];
        for (cond, name, pcs, want) in [
            ("tid == 42", "w", &in_main[..], true),
            ("$tid == 42 && tid != 41", "w", &in_main[..], true),
            ("tid", "w", &in_main[..], true),
            ("thread_name == \"worker\"", "worker", &in_main[..], true),
            ("thread_name == \"worker\"", "main", &in_main[..], false),
            ("thread_name != \"worker\"", "main", &in_main[..], true),
            ("!(thread_name == \"a b\")", "a b", &in_main[..], false),
            ("thread_name == \"q\\\"\\\\\"", "q\"\\", &in_main[..], true),
            ("caller(\"main\")", "w", &in_main[..], true),
            ("caller(\"main\", 1)", "w", &in_main[..], false),
            ("caller(\"main\", 2)", "w", &in_main[..], true),
            ("caller(\"main\", 32)", "w", &[0x40101e][..], true),
            ("caller(\"main\")", "w", &[0x401000][..], false),
            ("caller(\"main\")", "w", &[][..], false),
            (
                "rdi == 7 && caller(\"main\") && thread_name != \"x\"",
                "w",
                &in_main[..],
                true,
            ),
        ] {
            let (holds, _) = on_thread(cond, name, pcs).unwrap_or_else(|e| panic!("{cond}: {e:#}"));
            assert_eq!(holds, want, "{cond} on {name} {pcs:x?}");
        }
        // Whitespace inside a literal is kept; outside it is collapsed.
        let c = compile("thread_name  ==  \"a  b\"", &json!({}), &mut syms).unwrap();
        assert_eq!(c.text(), "thread_name == \"a  b\"");
        // The caller() symbol is listed with what it bound to.
        let c = compile("caller(\"main\", 4)", &json!({}), &mut syms).unwrap();
        assert_eq!(c.symbols_json().unwrap()[0]["symbol"], "caller(\"main\")");
        // `` `tid` `` is a symbol, `tid` the atom.
        let err = compile("`tid` == 1", &json!({}), &mut syms).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown register or symbol ``tid``"),
            "{err:#}"
        );
    }

    /// `caller()` unwinds only when evaluation reaches it: never after a false `&&`
    /// side or a true `||` side, once otherwise.
    #[test]
    fn caller_is_lazy_and_short_circuited() {
        for (cond, unwinds) in [
            ("rdi == 0 && caller(\"main\")", 0),
            ("rdi == 7 || caller(\"main\")", 0),
            ("thread_name == \"other\" && caller(\"main\", 32)", 0),
            ("rdi == 7 && caller(\"main\")", 1),
            ("rcx != 0 && caller(\"main\")", 0),
            ("caller(\"main\") || caller(\"main\", 2)", 1),
            ("!caller(\"main\", 1) && caller(\"main\", 2)", 2),
        ] {
            let (_, n) = on_thread(cond, "w", &[0x500000, 0x401010]).unwrap();
            assert_eq!(n, unwinds, "{cond}");
        }
    }

    #[test]
    fn thread_atom_syntax_is_checked_at_compile_time() {
        let err = |cond: &str| {
            let e = compile(cond, &json!({ "rdi": 1u64 }), &mut syms)
                .expect_err(&format!("{cond} refused"));
            format!("{e:#}")
        };
        for (cond, why) in [
            // String literals only for thread_name and caller().
            ("rdi == \"x\"", "strings are only for `thread_name"),
            (
                "\"worker\" == thread_name",
                "strings are only for `thread_name",
            ),
            ("thread_name", "`thread_name` takes `== \"name\"`"),
            ("thread_name > \"a\"", "`thread_name` takes `== \"name\"`"),
            ("thread_name == worker", "takes a string literal"),
            (
                "thread_name == \"unterminated",
                "unterminated string literal",
            ),
            ("thread_name == \"a\\n\"", "unknown escape"),
            ("thread_name == \"sixteen-bytes-xx\"", "at most 15"),
            // caller(): N in 1..=32, a known sized function.
            ("caller(\"main\", 0)", "out of range: 1 to 32"),
            ("caller(\"main\", 33)", "out of range: 1 to 32"),
            ("caller(\"main\", x)", "frame count `x`"),
            ("caller(\"main\" 4)", "missing `)`"),
            ("caller(main)", "takes a string literal"),
            ("caller(\"nosuch\")", "caller(\"nosuch\"): unknown function"),
            ("caller(\"g8\")", "is data, not a function"),
            ("caller(\"nope.so!f\")", "module nope.so is not loaded"),
        ] {
            let msg = err(cond);
            assert!(msg.contains(why), "{cond}: {msg}");
        }
        // Without a thread (the HTTP evaluate route), the atoms are errors, not 0.
        let regs = json!({ "rdi": 1u64 });
        for cond in ["tid", "thread_name == \"a\"", "caller(\"main\")"] {
            let e = evaluate_expr(cond, &regs, &mut syms, mem).unwrap_err();
            assert!(format!("{e:#}").contains("needs a thread"), "{cond}: {e:#}");
        }
        // Short-circuited away, they need no thread.
        assert!(!eval_condition("rdi == 0 && tid == 1", &regs, &mut syms, mem).unwrap());
    }

    /// A symbol named `caller`, used as a value with whitespace around it, binds as
    /// `caller` (no trailing space), once, as before the atom existed (#458).
    #[test]
    fn a_symbol_named_caller_keeps_its_written_form() {
        let names = |expr: &str| -> Vec<String> {
            let v = sym_eval(expr).unwrap();
            v["symbols"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|s| s["symbol"].as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_else(|| vec![v["symbol"].as_str().unwrap().to_string()])
        };
        assert_eq!(names("caller == &caller"), ["caller"]);
        assert_eq!(names("  caller   ==   &caller  "), ["caller"]);
        assert_eq!(names("caller + 1"), ["caller"]);
        assert_eq!(names("caller"), ["caller"]);
        let v = sym_eval("caller ").unwrap();
        assert_eq!(v["symbol"], "caller", "{v}");
        // Followed by `(`, even after whitespace, it is still the atom.
        let e = compile("caller (main)", &json!({}), &mut syms).unwrap_err();
        assert!(format!("{e:#}").contains("takes a string literal"), "{e:#}");
    }

    #[test]
    fn caller_arguments_are_echoed_as_written() {
        let err = |cond: &str| {
            let e = compile(cond, &json!({ "rdi": 1u64 }), &mut syms)
                .expect_err(&format!("{cond} refused"));
            format!("{e:#}")
        };
        assert!(err("caller(\"main\", -1)").contains("frame count `-1`"));
        assert!(err("caller(\"main\", \"3\")").contains("frame count `\"3\"`"));
        let msg = err("caller(\"rec\\\"\")");
        assert!(msg.contains(r#"caller("rec\"")"#), "{msg}");
        // A file:line is looked up as one only for caller() (FILE_LINE_MODULE).
        assert!(compile("caller(\"f.c:3\")", &json!({}), &mut syms).is_ok());
        let e = sym_eval("`f.c:3`").unwrap_err();
        assert!(format!("{e:#}").contains("unknown"), "{e:#}");
        // The HTTP route has no symbols: caller() says it needs a thread.
        let e = evaluate_expr("caller(\"main\")", &json!({}), &mut no_symbols, mem).unwrap_err();
        assert!(
            format!("{e:#}").contains("`caller` needs a thread"),
            "{e:#}"
        );
    }

    #[test]
    fn a_quote_inside_backticks_starts_no_literal() {
        assert_eq!(normalize_expr("`a\"b`  +  1").unwrap(), "`a\"b` + 1");
        assert_eq!(
            normalize_expr("thread_name == \"a  b\"").unwrap(),
            "thread_name == \"a  b\""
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
