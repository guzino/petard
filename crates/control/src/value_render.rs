// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Budgeted, gdb-like rendering of a value over a DWARF type graph (#445): structs and
//! unions (all members), arrays with repeats collapsed, character arrays and `char *` as
//! C strings, enums by name and flag enums as `(A | B)`, bitfields, pointers with their
//! symbol, followed one level per `depth` and marked `<unreadable>` or `<cycle>` when they
//! cannot be. Every cut is explicit in the text and listed in `truncated_by`. Reads go
//! through a [`Target`], so this module is pure and tested without a process.

use crate::symbols::dwarf_types::{Enc, Ty, TyId, TypeGraph};
use std::collections::BTreeSet;

/// A run of identical array elements longer than this collapses (gdb's
/// `repeat_count_threshold`).
const REPEAT_THRESHOLD: usize = 10;
/// Bytes read per step when looking for a `char *` string's NUL.
const STRING_STEP: usize = 64;

/// What a rendering may cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Levels of nested records and followed pointers.
    pub depth: usize,
    /// Array elements (a collapsed run counts as one) shown per array.
    pub max_elems: usize,
    /// Characters shown per string.
    pub max_string: usize,
    /// Target bytes read in all.
    pub max_bytes: usize,
    /// Characters of output.
    pub max_output: usize,
}

impl Budget {
    pub const DEFAULT: Budget = Budget {
        depth: 2,
        max_elems: 16,
        max_string: 256,
        max_bytes: 4096,
        max_output: 8192,
    };
    /// What `frame_locals` and `type_layout` show inline.
    pub const COMPACT: Budget = Budget {
        depth: 1,
        max_elems: 4,
        max_string: 64,
        max_bytes: 1024,
        max_output: 320,
    };
}

/// The process memory and symbols a rendering reads.
pub trait Target {
    /// `len` bytes at `addr`, or `None` when any of them cannot be read.
    fn read(&self, addr: u64, len: usize) -> Option<Vec<u8>>;
    /// `symbol` or `symbol+0x10` covering `addr`.
    fn symbol(&self, addr: u64) -> Option<String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    /// Which limits cut the output: `depth`, `elements`, `string`, `max_bytes`,
    /// `max_output`.
    pub truncated_by: Vec<&'static str>,
    pub bytes_read: usize,
    /// The value's own bytes could not be read at all.
    pub unreadable: bool,
}

/// Renders the value of type `ty` at `addr`.
pub fn render(
    g: &TypeGraph,
    ty: TyId,
    addr: u64,
    budget: &Budget,
    target: &dyn Target,
) -> Rendered {
    let mut r = Renderer {
        g,
        b: *budget,
        t: target,
        out: String::new(),
        cuts: BTreeSet::new(),
        bytes_read: 0,
        path: Vec::new(),
        holes: Vec::new(),
    };
    let size = g.size(ty);
    let bytes = match size {
        Some(0) => Some(Vec::new()),
        Some(n) => r.read_capped(addr, n as usize),
        // A flexible or unsized object: nothing of it is read up front.
        None => Some(Vec::new()),
    };
    let unreadable = bytes.is_none();
    match bytes {
        Some(b) => {
            if let Some(id) = g.strip(ty) {
                r.path.push((addr, id));
            }
            r.value(ty, addr, &b, budget.depth);
        }
        None => r.out.push_str(&format!("<unreadable at 0x{addr:x}>")),
    }
    if r.out.chars().count() > budget.max_output {
        let cut: String = r.out.chars().take(budget.max_output).collect();
        r.out = format!("{cut}... <max_output>");
        r.cuts.insert("max_output");
    }
    Rendered {
        text: r.out,
        truncated_by: r.cuts.into_iter().collect(),
        bytes_read: r.bytes_read,
        unreadable,
    }
}

struct Renderer<'g> {
    g: &'g TypeGraph,
    b: Budget,
    t: &'g dyn Target,
    out: String,
    cuts: BTreeSet<&'static str>,
    bytes_read: usize,
    /// Objects being rendered, outermost first: a pointer back to one is a cycle.
    path: Vec<(u64, TyId)>,
    /// Unreadable `[start, end)` ranges inside objects read page by page: the values
    /// there read `<unreadable>`, the rest of the object as usual.
    holes: Vec<(u64, u64)>,
}

impl Renderer<'_> {
    fn full(&self) -> bool {
        self.out.len() > self.b.max_output
    }

    /// Up to `len` bytes at `addr` within the byte budget (fewer when it runs out);
    /// `None` when they cannot be read.
    fn read_capped(&mut self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let left = self.b.max_bytes.saturating_sub(self.bytes_read);
        let n = len.min(left);
        if n < len {
            self.cuts.insert("max_bytes");
        }
        if n == 0 {
            return Some(Vec::new());
        }
        if let Some(bytes) = self.t.read(addr, n) {
            self.bytes_read += n;
            return Some(bytes);
        }
        // An object across an unmapped page (a struct at the end of a mapping): its
        // readable pages are read, and the rest marked as holes.
        let mut bytes = vec![0u8; n];
        let mut any = false;
        let holes_before = self.holes.len();
        let mut at = 0usize;
        while at < n {
            let addr_at = addr.wrapping_add(at as u64);
            let step = ((4096 - addr_at % 4096) as usize).min(n - at);
            match self.t.read(addr_at, step) {
                Some(b) if b.len() == step => {
                    bytes[at..at + step].copy_from_slice(&b);
                    self.bytes_read += step;
                    any = true;
                }
                _ => self
                    .holes
                    .push((addr_at, addr_at.wrapping_add(step as u64))),
            }
            at += step;
        }
        if !any {
            self.holes.truncate(holes_before);
            return None;
        }
        Some(bytes)
    }

    /// Whether any of `[addr, addr + len)` is in an unreadable hole.
    fn in_hole(&self, addr: u64, len: u64) -> bool {
        let end = addr.saturating_add(len.max(1));
        self.holes.iter().any(|&(s, e)| addr < e && s < end)
    }

    /// The value of `ty` at `addr` from `bytes` (its first bytes; fewer than its size
    /// when the byte budget cut the read).
    fn value(&mut self, ty: TyId, addr: u64, bytes: &[u8], depth: usize) {
        if self.full() {
            return;
        }
        let Some(id) = self.g.strip(ty) else {
            self.out.push_str("<void>");
            return;
        };
        let size = self.g.size(id).unwrap_or(0) as usize;
        let scalar = matches!(
            self.g.tys[id],
            Ty::Base { .. } | Ty::Enum { .. } | Ty::Pointer { .. }
        );
        // Records and arrays read their readable members; anything else in a hole is
        // unreadable as a whole.
        let char_array = matches!(&self.g.tys[id], Ty::Array { elem, .. } if self.g.is_char(*elem));
        let whole = scalar || char_array;
        if whole && !self.holes.is_empty() && self.in_hole(addr, size as u64) {
            self.out.push_str("<unreadable>");
            return;
        }
        if scalar && bytes.len() < size {
            self.out.push_str("<max_bytes>");
            self.cuts.insert("max_bytes");
            return;
        }
        match &self.g.tys[id] {
            Ty::Base { size, enc, name } => {
                let s = base_text(&bytes[..*size as usize], *enc, name);
                self.out.push_str(&s);
            }
            Ty::Enum {
                size,
                signed,
                values,
                ..
            } => {
                let raw = le(&bytes[..*size as usize]);
                let v = if *signed {
                    sext(raw, *size)
                } else {
                    raw as i64
                };
                self.out.push_str(&enum_text(v, values));
            }
            Ty::Pointer { target, .. } => {
                let p = le(&bytes[..8]);
                self.pointer(p, *target, depth);
            }
            Ty::Record {
                fields,
                declaration,
                expanded,
                ..
            } => {
                if *declaration && fields.is_empty() {
                    self.out.push_str("<incomplete type>");
                } else if depth == 0 || !expanded {
                    self.out.push_str("{...}");
                    self.cuts.insert("depth");
                } else {
                    let fields = fields.clone();
                    self.out.push('{');
                    let mut first = true;
                    self.fields(&fields, addr, bytes, depth - 1, &mut first);
                    self.out.push('}');
                }
            }
            Ty::Array { elem, count, .. } => {
                let (elem, count) = (*elem, *count);
                self.array(elem, count, addr, bytes, depth);
            }
            Ty::Func { .. } => match self.t.symbol(addr) {
                Some(s) => self.out.push_str(&format!("{{<code>}} 0x{addr:x} <{s}>")),
                None => self.out.push_str(&format!("{{<code>}} 0x{addr:x}")),
            },
            Ty::Opaque { name, .. } => self.out.push_str(&format!("<{name}>")),
            Ty::Alias { .. } => self.out.push_str("<?>"),
        }
    }

    /// `name = value` for each field; anonymous members' fields inline.
    fn fields(
        &mut self,
        fields: &[crate::symbols::dwarf_types::Field],
        addr: u64,
        bytes: &[u8],
        depth: usize,
        first: &mut bool,
    ) {
        for f in fields {
            if self.full() {
                return;
            }
            // An anonymous struct or union: its members read as the outer record's.
            if f.name.is_none() && f.bit_size.is_none() {
                if let (Some(off), Some(id)) = (f.offset, self.g.strip(f.ty)) {
                    if let Ty::Record { fields: inner, .. } = &self.g.tys[id] {
                        let inner = inner.clone();
                        let start = (off as usize).min(bytes.len());
                        self.fields(&inner, addr + off, &bytes[start..], depth, first);
                        continue;
                    }
                }
            }
            if !*first {
                self.out.push_str(", ");
            }
            *first = false;
            let name = f.name.clone().unwrap_or_else(|| "<anon>".into());
            if f.base {
                self.out.push_str(&format!("<{name}> = "));
                // A base class subobject is part of the record: it takes no level.
                if let Some(off) = f.offset.filter(|o| (*o as usize) < bytes.len()) {
                    let off = off as usize;
                    let rest = &bytes[off.min(bytes.len())..];
                    self.value(f.ty, addr + off as u64, rest, depth + 1);
                    continue;
                }
            } else {
                self.out.push_str(&format!("{name} = "));
            }
            if let Some(bits) = f.bit_size {
                match f.bit_offset {
                    Some(at) if self.in_hole(addr + at / 8, bits.div_ceil(8)) => {
                        self.out.push_str("<unreadable>")
                    }
                    Some(at) => self.bitfield(f.ty, bytes, at, bits),
                    None => self.out.push_str("<bitfield at an unknown position>"),
                }
                continue;
            }
            let Some(off) = f.offset else {
                self.out.push_str("<unknown offset>");
                continue;
            };
            let off = off as usize;
            let rest = &bytes[off.min(bytes.len())..];
            if off >= bytes.len() && self.g.size(f.ty).is_some_and(|n| n > 0) {
                self.out.push_str("<max_bytes>");
                self.cuts.insert("max_bytes");
                continue;
            }
            self.value(f.ty, addr + off as u64, rest, depth);
        }
    }

    fn bitfield(&mut self, ty: TyId, bytes: &[u8], at: u64, bits: u64) {
        let mut v: u64 = 0;
        for i in 0..bits.min(64) {
            let b = at + i;
            let Some(byte) = bytes.get((b / 8) as usize) else {
                self.out.push_str("<max_bytes>");
                self.cuts.insert("max_bytes");
                return;
            };
            v |= u64::from((byte >> (b % 8)) & 1) << i;
        }
        let signed_bits = |v: u64| -> i64 {
            if bits == 0 || bits >= 64 {
                v as i64
            } else {
                let shift = 64 - bits as u32;
                ((v << shift) as i64) >> shift
            }
        };
        let text = match self.g.strip(ty).map(|i| &self.g.tys[i]) {
            Some(Ty::Enum { values, signed, .. }) => {
                enum_text(if *signed { signed_bits(v) } else { v as i64 }, values)
            }
            Some(Ty::Base { enc: Enc::Bool, .. }) => (if v == 0 { "false" } else { "true" }).into(),
            Some(Ty::Base {
                enc: Enc::Signed | Enc::SChar,
                ..
            }) => signed_bits(v).to_string(),
            _ => v.to_string(),
        };
        self.out.push_str(&text);
    }

    fn pointer(&mut self, p: u64, target: Option<TyId>, depth: usize) {
        if p == 0 {
            self.out.push_str("0x0");
            return;
        }
        let sym = self.t.symbol(p);
        let mut head = format!("0x{p:x}");
        let pointee = target.and_then(|t| self.g.strip(t));
        // Functions and void: the address and its symbol.
        let followable = match pointee.map(|i| &self.g.tys[i]) {
            None | Some(Ty::Func { .. }) | Some(Ty::Opaque { .. }) => false,
            Some(Ty::Record {
                declaration,
                fields,
                ..
            }) => !(*declaration && fields.is_empty()),
            Some(_) => true,
        };
        if let Some(s) = &sym {
            head.push_str(&format!(" <{s}>"));
        }
        let Some(t) = target.filter(|_| followable) else {
            self.out.push_str(&head);
            return;
        };
        if self.g.is_char(t) {
            self.out.push_str(&head);
            self.out.push(' ');
            self.c_string(p);
            return;
        }
        let key = (p, pointee.unwrap_or(t));
        if self.path.contains(&key) {
            self.out.push_str(&format!("{head} <cycle>"));
            return;
        }
        if depth == 0 {
            self.out.push_str(&head);
            self.cuts.insert("depth");
            return;
        }
        let size = self.g.size(t).unwrap_or(0) as usize;
        match self.read_capped(p, size) {
            None => self.out.push_str(&format!("0x{p:x} <unreadable>")),
            Some(bytes) => {
                self.out.push_str(&format!("{head} -> "));
                self.path.push(key);
                // A record uses a level itself; anything else pointed at uses one here.
                let record = matches!(pointee.map(|i| &self.g.tys[i]), Some(Ty::Record { .. }));
                self.value(t, p, &bytes, if record { depth } else { depth - 1 });
                self.path.pop();
            }
        }
    }

    /// A `char *` target: up to `max_string` characters until a NUL.
    fn c_string(&mut self, p: u64) {
        let mut s = Vec::new();
        let mut at = p;
        let mut ended = false;
        let mut unmapped = false;
        while s.len() < self.b.max_string {
            let want = STRING_STEP.min(self.b.max_string - s.len());
            // Never across a page end: the next page may be unmapped.
            let to_page = (4096 - (at % 4096)) as usize;
            let want = want.min(to_page);
            let Some(chunk) = self.read_capped(at, want) else {
                if s.is_empty() {
                    self.out.push_str("<unreadable>");
                    return;
                }
                unmapped = true;
                break;
            };
            if chunk.is_empty() {
                break;
            }
            match chunk.iter().position(|&b| b == 0) {
                Some(i) => {
                    s.extend_from_slice(&chunk[..i]);
                    ended = true;
                    break;
                }
                None => s.extend_from_slice(&chunk),
            }
            at += chunk.len() as u64;
        }
        self.out.push('"');
        self.out.push_str(&escape(&s, b'"'));
        self.out.push('"');
        if unmapped {
            // No NUL before unmapped memory: not a cut of the budget's.
            self.out
                .push_str(&format!(" <unreadable after {} bytes>", s.len()));
        } else if !ended {
            self.out.push_str("...");
            self.cuts.insert("string");
        }
    }

    fn array(&mut self, elem: TyId, count: Option<u64>, addr: u64, bytes: &[u8], depth: usize) {
        let Some(count) = count else {
            self.out
                .push_str(&format!("<flexible array at 0x{addr:x}, length unknown>"));
            return;
        };
        let esize = self.g.size(elem).unwrap_or(0) as usize;
        if self.g.is_char(elem) && esize == 1 {
            self.char_array(bytes, count as usize);
            return;
        }
        if esize == 0 {
            self.out.push_str("{}");
            return;
        }
        let count = count as usize;
        let have = (bytes.len() / esize).min(count);
        self.out.push('{');
        let mut i = 0;
        let mut blocks = 0;
        while i < have {
            if self.full() {
                break;
            }
            if blocks == self.b.max_elems {
                break;
            }
            let this = &bytes[i * esize..(i + 1) * esize];
            let mut run = 1;
            while i + run < have && &bytes[(i + run) * esize..(i + run + 1) * esize] == this {
                run += 1;
            }
            if blocks > 0 {
                self.out.push_str(", ");
            }
            let at = addr + (i * esize) as u64;
            self.value(elem, at, this, depth);
            if run > REPEAT_THRESHOLD {
                self.out.push_str(&format!(" <repeats {run} times>"));
                i += run;
            } else {
                i += 1;
            }
            blocks += 1;
        }
        if i < count {
            if i == have && have < count && blocks < self.b.max_elems && !self.full() {
                // The byte budget ended the read before the elements did.
                if blocks > 0 {
                    self.out.push_str(", ");
                }
                self.out.push_str("<max_bytes>");
                self.cuts.insert("max_bytes");
            } else {
                self.cuts.insert("elements");
            }
            self.out.push_str(&format!("... (+{})", count - i));
        }
        self.out.push('}');
    }

    /// A character array as gdb prints it: one trailing NUL taken as the terminator,
    /// long runs of one character as `'c' <repeats N times>`, the rest quoted.
    fn char_array(&mut self, bytes: &[u8], count: usize) {
        let mut shown = &bytes[..bytes.len().min(count)];
        let mut cut = shown.len() < count;
        if shown.len() > self.b.max_string {
            shown = &shown[..self.b.max_string];
            cut = true;
            self.cuts.insert("string");
        }
        if !cut && shown.last() == Some(&0) {
            shown = &shown[..shown.len() - 1];
        }
        let mut parts: Vec<String> = Vec::new();
        let mut quoted: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < shown.len() {
            let c = shown[i];
            let mut run = 1;
            while i + run < shown.len() && shown[i + run] == c {
                run += 1;
            }
            if run > REPEAT_THRESHOLD {
                if !quoted.is_empty() {
                    parts.push(format!("\"{}\"", escape(&quoted, b'"')));
                    quoted.clear();
                }
                parts.push(format!("'{}' <repeats {run} times>", escape(&[c], b'\'')));
            } else {
                quoted.extend_from_slice(&shown[i..i + run]);
            }
            i += run;
        }
        if !quoted.is_empty() || parts.is_empty() {
            parts.push(format!("\"{}\"", escape(&quoted, b'"')));
        }
        self.out.push_str(&parts.join(", "));
        if cut {
            self.out.push_str("...");
            if bytes.len() < count.min(self.b.max_string) {
                self.cuts.insert("max_bytes");
            }
        }
    }
}

fn le(b: &[u8]) -> u64 {
    let mut w = [0u8; 8];
    let n = b.len().min(8);
    w[..n].copy_from_slice(&b[..n]);
    u64::from_le_bytes(w)
}

fn sext(raw: u64, size: u64) -> i64 {
    if size == 0 || size >= 8 {
        return raw as i64;
    }
    let shift = 64 - 8 * size as u32;
    ((raw << shift) as i64) >> shift
}

/// gdb's escapes: `\n`, `\t`, `\\`, the quote, and octal for other non-printables.
fn escape(bytes: &[u8], quote: u8) -> String {
    let mut s = String::new();
    for &b in bytes {
        match b {
            b'\n' => s.push_str("\\n"),
            b'\t' => s.push_str("\\t"),
            b'\r' => s.push_str("\\r"),
            b'\\' => s.push_str("\\\\"),
            _ if b == quote => {
                s.push('\\');
                s.push(b as char);
            }
            0x20..=0x7e => s.push(b as char),
            _ => s.push_str(&format!("\\{b:03o}")),
        }
    }
    s
}

/// A base type's value as gdb prints it; `name` tells an x87 `long double` from a
/// `_Float128` of the same size.
fn base_text(b: &[u8], enc: Enc, name: &str) -> String {
    let raw = le(b);
    let n = b.len() as u64;
    match enc {
        Enc::Bool => match raw {
            0 => "false".into(),
            1 => "true".into(),
            v => v.to_string(),
        },
        Enc::Float => match n {
            4 => float_text(
                f64::from(f32::from_bits(raw as u32)),
                9,
                u64::from(raw as u32 & 0x7f_ffff),
            ),
            8 => float_text(f64::from_bits(raw), 17, raw & 0xf_ffff_ffff_ffff),
            10 | 12 | 16 if name.contains("long double") => x87_text(b),
            16 if name.contains("128") && !name.contains("Decimal") => binary128_text(b, name),
            _ => format!("<{}-byte float 0x{}>", n, hex_be(b)),
        },
        Enc::Signed if n == 16 => i128::from_le_bytes(b.try_into().unwrap_or([0; 16])).to_string(),
        Enc::Unsigned if n == 16 => {
            u128::from_le_bytes(b.try_into().unwrap_or([0; 16])).to_string()
        }
        Enc::SChar | Enc::UChar if n == 1 => {
            let v = if enc == Enc::SChar {
                i64::from(raw as u8 as i8)
            } else {
                raw as i64
            };
            format!("{v} '{}'", escape(&[raw as u8], b'\''))
        }
        Enc::Signed | Enc::SChar => {
            if n > 8 {
                format!("0x{}", hex_be(b))
            } else {
                sext(raw, n).to_string()
            }
        }
        _ => {
            if n > 8 {
                format!("0x{}", hex_be(b))
            } else {
                raw.to_string()
            }
        }
    }
}

/// A float as gdb's `%g` prints it with `digits` significant digits (17 for `double`, 9
/// for `float`: enough to read back the same value): fixed notation for exponents from
/// -4 to `digits - 1`, else scientific with at least two exponent digits, trailing zeros
/// dropped; `inf`, `-inf`, and `nan(0x<mantissa>)` as gdb names them.
fn float_text(v: f64, digits: usize, mantissa: u64) -> String {
    let sign = if v.is_sign_negative() { "-" } else { "" };
    if v.is_nan() {
        return format!("{sign}nan(0x{mantissa:x})");
    }
    if v.is_infinite() {
        return format!("{sign}inf");
    }
    if v == 0.0 {
        return format!("{sign}0");
    }
    // The decimal exponent after rounding to `digits` significant digits.
    let sci = format!("{:.*e}", digits - 1, v);
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    if exp < -4 || exp >= digits as i32 {
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{}e{esign}{:02}", trim(mant), exp.unsigned_abs())
    } else {
        let decimals = (digits as i32 - 1 - exp).max(0) as usize;
        trim(&format!("{v:.decimals$}"))
    }
}

/// An x87 80-bit extended `long double` (its first 10 bytes): exact when it fits a
/// `double` (as gdb's 18 digits then read), else approximately, marked as such with its
/// bytes.
fn x87_text(b: &[u8]) -> String {
    if b.len() < 10 {
        return format!("<{}-byte long double>", b.len());
    }
    let mantissa = le(&b[..8]);
    let se = u16::from_le_bytes([b[8], b[9]]);
    let negative = se & 0x8000 != 0;
    let exp = i32::from(se & 0x7fff);
    let sign = if negative { "-" } else { "" };
    // The explicit integer bit clear with a nonzero exponent: a pseudo-infinity,
    // pseudo-NaN or unnormal, which the x87 (since the 387) and glibc's printf treat as
    // invalid, a NaN (#875).
    if exp != 0 && mantissa >> 63 == 0 {
        return format!("{sign}nan <invalid long double 0x{}>", hex_be(&b[..10]));
    }
    if exp == 0x7fff {
        return match mantissa << 1 {
            0 => format!("{sign}inf"),
            _ => format!("{sign}nan(0x{mantissa:x})"),
        };
    }
    if mantissa == 0 {
        return format!("{sign}0");
    }
    // value = mantissa * 2^(exp - 16383 - 63); a denormal (exponent field 0) has the
    // exponent of the smallest normal, -16382.
    let unbiased = exp - 16383;
    let exact = mantissa.trailing_zeros() >= 11 && (-1022..=1023).contains(&unbiased);
    let e = if exp == 0 { -16382 } else { unbiased };
    if exact {
        let v = scale2(mantissa as f64 / 2f64.powi(63), e);
        float_text(if negative { -v } else { v }, 18, 0)
    } else {
        format!(
            "~{} <long double 0x{}>",
            approx_text(u128::from(mantissa), e - 63, negative),
            hex_be(&b[..10])
        )
    }
}

/// `x * 2^e`, rounded once (an `ldexp`): scaled in steps a double holds, so an exponent
/// past a double's range neither overflows nor flushes the factor to 0 on the way (#875).
fn scale2(mut x: f64, mut e: i32) -> f64 {
    while e > 1000 {
        x *= 2f64.powi(1000);
        e -= 1000;
    }
    while e < -1000 {
        x *= 2f64.powi(-1000);
        e += 1000;
    }
    x * 2f64.powi(e)
}

/// `mant * 2^e2` (`mant` not 0), negated when `negative`, as an approximation of a wider
/// float: with 17 significant digits when a double holds it as a normal number, else
/// (beyond a double's range or below its normal one, where a subnormal double keeps
/// fewer digits) in decimal with 15, rounded from its exact value as printf's `%.14e`
/// rounds it (#875).
fn approx_text(mant: u128, e2: i32, negative: bool) -> String {
    let v = scale2(mant as f64, e2);
    if v.is_finite() && v.abs() >= f64::MIN_POSITIVE {
        return float_text(if negative { -v } else { v }, 17, 0);
    }
    let (digits, exp10) = rounded_decimal(mant, e2, 15);
    let (first, rest) = digits.split_at(1);
    let rest = rest.trim_end_matches('0');
    let sign = if negative { "-" } else { "" };
    let dot = if rest.is_empty() { "" } else { "." };
    let esign = if exp10 < 0 { '-' } else { '+' };
    format!(
        "{sign}{first}{dot}{rest}e{esign}{:02}",
        exp10.unsigned_abs()
    )
}

/// The exact value `mant * 2^e2` (`mant` not 0) rounded to `n` significant decimal
/// digits, ties to even: the digits, and the decimal exponent of the first one. Exact
/// big-integer arithmetic (#875): `mant << e2`, or `mant * 5^-e2` scaled by `10^e2`. At
/// the extremes (a binary128 subnormal) that is a number of about 39000 bits.
fn rounded_decimal(mant: u128, e2: i32, n: usize) -> (String, i32) {
    let mut big: Vec<u64> = vec![mant as u64, (mant >> 64) as u64];
    let mut scale10 = 0i32;
    if e2 >= 0 {
        let (limbs, bits) = ((e2 / 64) as usize, (e2 % 64) as u32);
        if bits > 0 {
            let mut carry = 0u64;
            for limb in &mut big {
                let next = *limb >> (64 - bits);
                *limb = (*limb << bits) | carry;
                carry = next;
            }
            big.push(carry);
        }
        big.splice(0..0, std::iter::repeat_n(0, limbs));
    } else {
        // 5^27 is the largest power of 5 below 2^64.
        let mut k = e2.unsigned_abs();
        while k > 0 {
            let step = k.min(27);
            big_mul_small(&mut big, 5u64.pow(step));
            k -= step;
        }
        scale10 = e2;
    }
    // Decimal, 19 digits at a time from the low end.
    let mut chunks = Vec::new();
    while big.iter().any(|&l| l != 0) {
        chunks.push(big_divmod_small(&mut big, 10_000_000_000_000_000_000));
    }
    let mut all = chunks.pop().map(|c| c.to_string()).unwrap_or_default();
    for c in chunks.iter().rev() {
        all.push_str(&format!("{c:019}"));
    }
    let exp10 = all.len() as i32 - 1 + scale10;
    if all.len() <= n {
        return (format!("{all:0<n$}"), exp10);
    }
    let (kept, dropped) = all.split_at(n);
    let mut digits = kept.as_bytes().to_vec();
    let first = dropped.as_bytes()[0];
    let beyond = dropped.bytes().skip(1).any(|d| d != b'0');
    let odd = digits[n - 1] % 2 == 1;
    if first > b'5' || (first == b'5' && (beyond || odd)) {
        let mut i = n;
        loop {
            if i == 0 {
                // 99..9 rounded up: 10..0, one decimal place higher.
                digits.insert(0, b'1');
                digits.truncate(n);
                return (String::from_utf8(digits).unwrap_or_default(), exp10 + 1);
            }
            i -= 1;
            if digits[i] == b'9' {
                digits[i] = b'0';
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    (String::from_utf8(digits).unwrap_or_default(), exp10)
}

/// `big *= m` (little-endian 64-bit limbs).
fn big_mul_small(big: &mut Vec<u64>, m: u64) {
    let mut carry = 0u128;
    for limb in big.iter_mut() {
        let p = u128::from(*limb) * u128::from(m) + carry;
        *limb = p as u64;
        carry = p >> 64;
    }
    if carry != 0 {
        big.push(carry as u64);
    }
}

/// `big /= d`, returning the remainder; drops the high zero limbs.
fn big_divmod_small(big: &mut Vec<u64>, d: u64) -> u64 {
    let mut rem = 0u128;
    for limb in big.iter_mut().rev() {
        let cur = (rem << 64) | u128::from(*limb);
        *limb = (cur / u128::from(d)) as u64;
        rem = cur % u128::from(d);
    }
    while big.last() == Some(&0) {
        big.pop();
    }
    rem as u64
}

/// An IEEE binary128 (`_Float128`, `__float128`, #852): exact when it fits a `double`, then
/// with the 36 significant digits that read back the same binary128; else approximately,
/// marked as such with its bytes.
fn binary128_text(b: &[u8], name: &str) -> String {
    let lo = le(&b[..8]);
    let hi = le(&b[8..16]);
    let negative = hi >> 63 != 0;
    let exp = ((hi >> 48) & 0x7fff) as i32;
    // The 112-bit fraction: 48 bits in `hi`, 64 in `lo`.
    let frac_hi = hi & 0xffff_ffff_ffff;
    let sign = if negative { "-" } else { "" };
    if exp == 0x7fff {
        let fraction = (u128::from(frac_hi) << 64) | u128::from(lo);
        return match fraction {
            0 => format!("{sign}inf"),
            _ => format!("{sign}nan(0x{fraction:x})"),
        };
    }
    if exp == 0 && frac_hi == 0 && lo == 0 {
        return format!("{sign}0");
    }
    let unbiased = exp - 16383;
    // The top 52 fraction bits, as a double keeps them.
    let frac52 = (frac_hi << 4) | (lo >> 60);
    let fits = exp != 0 && lo & ((1 << 60) - 1) == 0 && (-1022..=1023).contains(&unbiased);
    if fits {
        let bits = (u64::from(negative) << 63) | (((unbiased + 1023) as u64) << 52) | frac52;
        return float_text(f64::from_bits(bits), 36, 0);
    }
    // 1.fraction (0.fraction when subnormal) times 2^unbiased: the 113-bit significand
    // times 2^(unbiased - 112).
    let lead = if exp == 0 { 0 } else { 1u128 << 112 };
    let unbiased = if exp == 0 { -16382 } else { unbiased };
    let mant = lead | (u128::from(frac_hi) << 64) | u128::from(lo);
    format!(
        "~{} <{name} 0x{}>",
        approx_text(mant, unbiased - 112, negative),
        hex_be(&b[..16])
    )
}

fn hex_be(b: &[u8]) -> String {
    b.iter().rev().map(|x| format!("{x:02x}")).collect()
}

/// The value `raw` (as a register holds it) of `ty` when that is an enum: its
/// enumerator's name or flag set, as [`render`] shows it.
pub fn enum_value_text(g: &TypeGraph, ty: TyId, raw: u64) -> Option<String> {
    let Ty::Enum {
        size,
        signed,
        values,
        ..
    } = &g.tys[g.strip(ty)?]
    else {
        return None;
    };
    let raw = match *size {
        1..=7 => raw & ((1u64 << (8 * size)) - 1),
        _ => raw,
    };
    let v = if *signed {
        sext(raw, *size)
    } else {
        raw as i64
    };
    Some(enum_text(v, values))
}

/// An enumerator's name; a flag enum's set bits as `(A | B)`, with `unknown: 0x..` for
/// bits no enumerator names; any other value as a number.
fn enum_text(v: i64, values: &[(String, i64)]) -> String {
    if let Some((n, _)) = values.iter().find(|(_, x)| *x == v) {
        return n.clone();
    }
    // A flag enum (gdb's test): non-negative values whose bits do not overlap.
    let flags: Vec<&(String, i64)> = values.iter().filter(|(_, x)| *x != 0).collect();
    let mut seen = 0i64;
    let is_flags = !flags.is_empty()
        && flags.iter().all(|(_, x)| {
            let ok = *x > 0 && seen & *x == 0;
            seen |= *x;
            ok
        });
    if is_flags && v > 0 {
        let mut names = Vec::new();
        let mut rest = v;
        for (n, x) in &flags {
            if rest & *x == *x {
                names.push(n.clone());
                rest &= !*x;
            }
        }
        if rest != 0 {
            names.push(format!("unknown: 0x{rest:x}"));
        }
        return format!("({})", names.join(" | "));
    }
    v.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::dwarf_types::Field;
    use std::collections::HashMap;

    struct Mem {
        bytes: HashMap<u64, u8>,
        syms: Vec<(u64, &'static str)>,
    }

    impl Mem {
        fn new() -> Self {
            Self {
                bytes: HashMap::new(),
                syms: Vec::new(),
            }
        }
        fn put(&mut self, at: u64, b: &[u8]) {
            for (i, x) in b.iter().enumerate() {
                self.bytes.insert(at + i as u64, *x);
            }
        }
    }

    impl Target for Mem {
        fn read(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
            (0..len as u64)
                .map(|i| self.bytes.get(&(addr + i)).copied())
                .collect()
        }
        fn symbol(&self, addr: u64) -> Option<String> {
            self.syms
                .iter()
                .find(|(a, _)| *a == addr)
                .map(|(_, s)| s.to_string())
        }
    }

    fn graph(tys: Vec<Ty>) -> TypeGraph {
        TypeGraph {
            tys,
            root: 0,
            capped: false,
        }
    }

    fn base(name: &str, size: u64, enc: Enc) -> Ty {
        Ty::Base {
            name: name.into(),
            size,
            enc,
        }
    }

    fn field(name: &str, offset: u64, ty: TyId) -> Field {
        Field {
            name: Some(name.into()),
            offset: Some(offset),
            bit_size: None,
            bit_offset: None,
            base: false,
            ty,
        }
    }

    #[test]
    fn char_arrays_read_as_gdb_prints_them() {
        let g = graph(vec![
            base("char", 1, Enc::SChar),
            Ty::Array {
                name: "char[16]".into(),
                elem: 0,
                count: Some(16),
            },
            Ty::Array {
                name: "char[8]".into(),
                elem: 0,
                count: Some(8),
            },
        ]);
        let mut m = Mem::new();
        m.put(0x1000, b"GET\0\0\0\0\0\0\0\0\0\0\0\0\0");
        m.put(0x2000, b"a\"b\n\x01\0\0\0");
        let r = render(&g, 1, 0x1000, &Budget::DEFAULT, &m);
        assert_eq!(r.text, "\"GET\", '\\000' <repeats 12 times>");
        let r = render(&g, 2, 0x2000, &Budget::DEFAULT, &m);
        assert_eq!(r.text, "\"a\\\"b\\n\\001\\000\\000\"");
        assert!(r.truncated_by.is_empty());
        let r = render(&g, 0, 0x1000, &Budget::DEFAULT, &m);
        assert_eq!(r.text, "71 'G'");
    }

    #[test]
    fn arrays_collapse_repeats_and_cut_at_max_elems() {
        let g = graph(vec![
            base("int", 4, Enc::Signed),
            Ty::Array {
                name: "int[40]".into(),
                elem: 0,
                count: Some(40),
            },
        ]);
        let mut m = Mem::new();
        for i in 0..40u32 {
            let v: i32 = if (3..20).contains(&i) { 7 } else { i as i32 };
            m.put(0x1000 + 4 * u64::from(i), &v.to_le_bytes());
        }
        let b = Budget {
            max_elems: 5,
            ..Budget::DEFAULT
        };
        let r = render(&g, 1, 0x1000, &b, &m);
        assert_eq!(r.text, "{0, 1, 2, 7 <repeats 17 times>, 20... (+19)}");
        assert_eq!(r.truncated_by, ["elements"]);
    }

    #[test]
    fn enums_name_values_and_flag_sets() {
        let vals = |v: &[(&str, i64)]| v.iter().map(|(n, x)| (n.to_string(), *x)).collect();
        let color: Vec<(String, i64)> = vals(&[("RED", 1), ("GREEN", 2), ("BLUE", 3)]);
        let flags: Vec<(String, i64)> = vals(&[("F_A", 1), ("F_B", 2), ("F_C", 8)]);
        assert_eq!(enum_text(2, &color), "GREEN");
        // Overlapping values (3 = 1 | 2): not a flag enum, so an unnamed value is a number.
        assert_eq!(enum_text(7, &color), "7");
        // gdb's rule: {0, 1, 2} has disjoint non-zero bits, so it reads as flags.
        let seq: Vec<(String, i64)> = vals(&[("A", 0), ("B", 1), ("C", 2)]);
        assert_eq!(enum_text(7, &seq), "(B | C | unknown: 0x4)");
        assert_eq!(enum_text(3, &flags), "(F_A | F_B)");
        assert_eq!(enum_text(9 | 16, &flags), "(F_A | F_C | unknown: 0x10)");
        assert_eq!(enum_text(0, &flags), "0");
        // Only bits no enumerator names: still a flag set, as gdb prints it.
        assert_eq!(enum_text(4, &flags), "(unknown: 0x4)");
        assert_eq!(enum_text(0x40, &flags), "(unknown: 0x40)");
    }

    #[test]
    fn pointers_follow_detect_cycles_and_unreadable_targets() {
        // struct node { struct node *next; int key; }
        let mut g = graph(vec![
            base("int", 4, Enc::Signed),
            Ty::Opaque {
                name: "struct node".into(),
                size: Some(16),
            },
            Ty::Pointer {
                name: "struct node *".into(),
                target: Some(1),
            },
        ]);
        g.tys[1] = Ty::Record {
            name: "struct node".into(),
            union: false,
            size: Some(16),
            fields: vec![field("next", 0, 2), field("key", 8, 0)],
            declaration: false,
            expanded: true,
        };
        let mut m = Mem::new();
        // a -> b -> a (cycle); c -> unmapped.
        m.put(0x1000, &0x2000u64.to_le_bytes());
        m.put(0x1008, &1i32.to_le_bytes());
        m.put(0x100c, &[0; 4]);
        m.put(0x2000, &0x1000u64.to_le_bytes());
        m.put(0x2008, &2i32.to_le_bytes());
        m.put(0x200c, &[0; 4]);
        m.put(0x3000, &0xdead0000u64.to_le_bytes());
        m.put(0x3008, &[3, 0, 0, 0, 0, 0, 0, 0]);
        let b = Budget {
            depth: 5,
            ..Budget::DEFAULT
        };
        let r = render(&g, 1, 0x1000, &b, &m);
        assert_eq!(
            r.text,
            "{next = 0x2000 -> {next = 0x1000 <cycle>, key = 2}, key = 1}"
        );
        let r = render(&g, 1, 0x3000, &b, &m);
        assert_eq!(r.text, "{next = 0xdead0000 <unreadable>, key = 3}");
        // Depth 1: the pointer is shown, not followed, and the cut is named.
        let r = render(
            &g,
            1,
            0x1000,
            &Budget {
                depth: 1,
                ..Budget::DEFAULT
            },
            &m,
        );
        assert_eq!(r.text, "{next = 0x2000, key = 1}");
        assert_eq!(r.truncated_by, ["depth"]);
        let r = render(&g, 1, 0x9000, &b, &m);
        assert!(r.unreadable);
    }

    #[test]
    fn bitfields_unions_and_budgets() {
        // struct { unsigned a:3; int b:5; } in one byte-addressed word; union { int i; float f; }
        let g = graph(vec![
            base("unsigned int", 4, Enc::Unsigned),
            base("int", 4, Enc::Signed),
            Ty::Record {
                name: "struct bits".into(),
                union: false,
                size: Some(4),
                fields: vec![
                    Field {
                        name: Some("a".into()),
                        offset: None,
                        bit_size: Some(3),
                        bit_offset: Some(0),
                        base: false,
                        ty: 0,
                    },
                    Field {
                        name: Some("b".into()),
                        offset: None,
                        bit_size: Some(5),
                        bit_offset: Some(3),
                        base: false,
                        ty: 1,
                    },
                ],
                declaration: false,
                expanded: true,
            },
            base("float", 4, Enc::Float),
            Ty::Record {
                name: "union u".into(),
                union: true,
                size: Some(4),
                fields: vec![field("i", 0, 1), field("f", 0, 3)],
                declaration: false,
                expanded: true,
            },
            Ty::Array {
                name: "int[1000000]".into(),
                elem: 1,
                count: Some(1_000_000),
            },
        ]);
        let mut m = Mem::new();
        // a = 5 (101), b = -2 (11110): byte = 11110_101 = 0xf5
        m.put(0x1000, &[0xf5, 0, 0, 0]);
        m.put(0x2000, &1.5f32.to_bits().to_le_bytes());
        let r = render(&g, 2, 0x1000, &Budget::DEFAULT, &m);
        assert_eq!(r.text, "{a = 5, b = -2}");
        let r = render(&g, 4, 0x2000, &Budget::DEFAULT, &m);
        assert_eq!(r.text, "{i = 1069547520, f = 1.5}");
        // 1M ints: only max_bytes are read, the text stays small and says why.
        for i in 0..2048u64 {
            m.put(0x10_0000 + 4 * i, &(i as i32 * 3).to_le_bytes());
        }
        let r = render(&g, 5, 0x10_0000, &Budget::DEFAULT, &m);
        assert_eq!(r.bytes_read, 4096);
        assert!(r.text.starts_with("{0, 3, 6, 9,"), "{}", r.text);
        assert!(r.text.ends_with("... (+999984)}"), "{}", r.text);
        assert!(r.truncated_by.contains(&"elements"));
        assert!(r.truncated_by.contains(&"max_bytes"));
        let tiny = Budget {
            max_output: 10,
            ..Budget::DEFAULT
        };
        let r = render(&g, 5, 0x10_0000, &tiny, &m);
        assert!(r.text.ends_with("... <max_output>"), "{}", r.text);
        assert!(r.truncated_by.contains(&"max_output"));
    }

    #[test]
    fn floats_read_as_gdb_g_with_round_trip_digits() {
        let d = |v: f64| float_text(v, 17, v.to_bits() & 0xf_ffff_ffff_ffff);
        let f = |v: f32| base_text(&v.to_bits().to_le_bytes(), Enc::Float, "float");
        // Expected strings are C's printf("%.17g") / printf("%.9g"), as gdb prints them.
        assert_eq!(d(1e300), "1.0000000000000001e+300");
        assert_eq!(d(1e-300), "1e-300");
        assert_eq!(
            d(5e-324),
            "4.9406564584124654e-324",
            "the smallest denormal"
        );
        assert_eq!(d(0.1), "0.10000000000000001");
        assert_eq!(d(1.5), "1.5");
        assert_eq!(d(100.0), "100");
        assert_eq!(d(1e16), "10000000000000000");
        assert_eq!(d(1e17), "1e+17");
        assert_eq!(d(0.0001), "0.0001");
        assert_eq!(d(1e-5), "1.0000000000000001e-05");
        assert_eq!(d(-0.0), "-0");
        assert_eq!(d(f64::INFINITY), "inf");
        assert_eq!(d(f64::NEG_INFINITY), "-inf");
        assert_eq!(d(f64::NAN), "nan(0x8000000000000)");
        assert_eq!(f(0.1), "0.100000001");
        assert_eq!(f(3.4e38), "3.39999995e+38");
        assert_eq!(f(1e-45), "1.40129846e-45");
        assert_eq!(f(16_777_216.0), "16777216");
        assert_eq!(f(1e9), "1e+09");
        assert_eq!(f(-f32::NAN), "-nan(0x400000)");
        assert_eq!(f(f32::INFINITY), "inf");
    }

    #[test]
    fn rounded_decimal_rounds_the_exact_value_ties_to_even() {
        assert_eq!(rounded_decimal(125, 0, 2), ("12".to_string(), 2));
        assert_eq!(rounded_decimal(135, 0, 2), ("14".to_string(), 2));
        assert_eq!(rounded_decimal(1251, 0, 2), ("13".to_string(), 3));
        assert_eq!(rounded_decimal(999, 0, 2), ("10".to_string(), 3));
        // 0.5 and 3 * 2^70 = 3541774862152233910272.
        assert_eq!(rounded_decimal(1, -1, 3), ("500".to_string(), -1));
        assert_eq!(rounded_decimal(3, 70, 4), ("3542".to_string(), 21));
    }

    #[test]
    fn long_double_int128_and_odd_floats() {
        let x87 = |mantissa: u64, se: u16| {
            let mut b = mantissa.to_le_bytes().to_vec();
            b.extend_from_slice(&se.to_le_bytes());
            b.extend_from_slice(&[0; 6]);
            base_text(&b, Enc::Float, "long double")
        };
        // 1.5 = 1.1b * 2^0: integer bit and the next one set.
        assert_eq!(x87(0xc000_0000_0000_0000, 0x3fff), "1.5");
        assert_eq!(x87(0xc000_0000_0000_0000, 0xbfff), "-1.5");
        assert_eq!(x87(0x8000_0000_0000_0000, 0x3fff + 10), "1024");
        assert_eq!(x87(0, 0), "0");
        assert_eq!(x87(0x8000_0000_0000_0000, 0x7fff), "inf");
        assert_eq!(
            x87(0xc000_0000_0000_0000, 0xffff),
            "-nan(0xc000000000000000)"
        );
        // Beyond a double's range and below its normal one (#875): in decimal.
        let t = x87(0x8000_0000_0000_0000, 0x7ffe);
        assert!(
            t.starts_with("~5.94865747678616e+4931 <long double "),
            "{t}"
        );
        let t = x87(0xc000_0000_0000_0000, 0x3bf9);
        assert!(t.starts_with("~1.30375421396906e-310 <long double "), "{t}");
        // Out of a double's range, the 15 digits are those of the exact value, as printf's
        // `%.14Le` rounds it, not of a logarithm (#875): these two came out one off.
        let t = x87(0x8b9c_7bec_3d9c_1724, 0x678f);
        assert!(t.starts_with("~7.40468486533487e+3048 <"), "{t}");
        let t = x87(0x8d6d_e72e_f5a2_d879, 0x357f);
        assert!(t.starts_with("~7.49378285518118e-810 <"), "{t}");
        // Invalid encodings (#875): the integer bit clear with a nonzero exponent is a
        // NaN to the x87 and to glibc's printf, not a number or `inf`.
        assert_eq!(
            x87(0x4000_0000_0000_0000, 0x3fff),
            "nan <invalid long double 0x3fff4000000000000000>"
        );
        assert_eq!(
            x87(0, 0x7fff),
            "nan <invalid long double 0x7fff0000000000000000>"
        );
        assert_eq!(
            x87(0x4000_0000_0000_0000, 0xffff),
            "-nan <invalid long double 0xffff4000000000000000>"
        );
        // A pseudo-denormal (exponent 0, integer bit set) is valid: 2^-16382.
        assert!(x87(0x8000_0000_0000_0000, 0).starts_with("~3.36210314311209e-4932 <"));
        // More precision than a double holds: approximate, and says so with its bytes.
        let t = x87(0x8000_0000_0000_0001, 0x3fff);
        assert!(
            t.starts_with("~1 <long double 0x3fff8000000000000001>"),
            "{t}"
        );
        // __int128 in decimal, signed and unsigned.
        let i = i128::MIN.to_le_bytes();
        assert_eq!(
            base_text(&i, Enc::Signed, "__int128"),
            "-170141183460469231731687303715884105728"
        );
        let u = u128::MAX.to_le_bytes();
        assert_eq!(
            base_text(&u, Enc::Unsigned, "unsigned __int128"),
            "340282366920938463463374607431768211455"
        );
        // _Float128 (#852): exact when a double holds it, else approximate with its
        // bytes; inf and nan as gdb names them.
        let f128 = |hi: u64, lo: u64| {
            let mut b = lo.to_le_bytes().to_vec();
            b.extend_from_slice(&hi.to_le_bytes());
            base_text(&b, Enc::Float, "_Float128")
        };
        assert_eq!(f128(0, 0), "0");
        assert_eq!(f128(1 << 63, 0), "-0");
        assert_eq!(f128(0x3fff_8000_0000_0000, 0), "1.5");
        assert_eq!(f128(0xbfff_8000_0000_0000, 0), "-1.5");
        assert_eq!(f128(0x4009_0000_0000_0000, 0), "1024");
        assert_eq!(f128(0x3ffd_0000_0000_0000, 0), "0.25");
        // The double nearest 0.1, widened: its exact value, to 36 digits.
        assert_eq!(
            f128(0x3ffb_9999_9999_9999, 0xa000_0000_0000_0000),
            "0.100000000000000005551115123125782702"
        );
        // 0.1 as binary128 itself: more than a double holds.
        assert_eq!(
            f128(0x3ffb_9999_9999_9999, 0x9999_9999_9999_999a),
            "~0.10000000000000001 <_Float128 0x3ffb999999999999999999999999999a>"
        );
        assert_eq!(f128(0x7fff_0000_0000_0000, 0), "inf");
        assert_eq!(f128(0xffff_0000_0000_0000, 0), "-inf");
        assert_eq!(
            f128(0x7fff_8000_0000_0000, 0),
            "nan(0x8000000000000000000000000000)"
        );
        assert_eq!(f128(0x7fff_0000_0000_0000, 1), "nan(0x1)");
        // Beyond a double's range, and below its normal one (#875): in decimal, not
        // `~inf` or `~0`. 2^16383 = 5.94865747678615882...e+4931; 2^-16382 =
        // 3.36210314311209350...e-4932; 1.5 * 2^-1030 = 1.30375421396906331...e-310.
        assert!(
            f128(0x7ffe_0000_0000_0000, 0).starts_with("~5.94865747678616e+4931 <_Float128 "),
            "{}",
            f128(0x7ffe_0000_0000_0000, 0)
        );
        assert!(
            f128(0x0001_0000_0000_0000, 0).starts_with("~3.36210314311209e-4932 <_Float128 "),
            "{}",
            f128(0x0001_0000_0000_0000, 0)
        );
        assert!(
            f128(0xbbf9_8000_0000_0000, 0).starts_with("~-1.30375421396906e-310 <_Float128 "),
            "{}",
            f128(0xbbf9_8000_0000_0000, 0)
        );
        // All 113 bits count, not a double's 53 (#875).
        let t = f128(0x4df1_e5a8_6914_06be, 0x110d_7c25_ccf3_d0b3);
        assert!(t.starts_with("~9.01934440872686e+1074 <"), "{t}");
        // A binary128 subnormal, 3 * 2^-16494 = 1.94255253583140753...e-4965 (#875).
        assert!(
            f128(0, 3).starts_with("~1.94255253583141e-4965 <_Float128 "),
            "{}",
            f128(0, 3)
        );
        // Just inside a double's normal range: its 17 digits as before.
        assert!(f128(0x3c01_0000_0000_0000, 1).starts_with("~2.2250738585072014e-308 "));
        // A 16-byte float of another name is still shown as bytes: only binary128 is.
        assert_eq!(
            base_text(&[0; 16], Enc::Float, "_Decimal128"),
            "<16-byte float 0x00000000000000000000000000000000>"
        );
    }

    #[test]
    fn a_struct_across_an_unmapped_page_keeps_its_readable_fields() {
        // struct { int a; int b; char s[8]; struct inner { int x; } in; long z; } at the
        // end of a page: a, b and s readable, in and z on the unmapped next page.
        let g = graph(vec![
            Ty::Record {
                name: "struct edge".into(),
                union: false,
                size: Some(24),
                fields: vec![
                    field("a", 0, 1),
                    field("b", 4, 1),
                    field("s", 8, 2),
                    field("in", 16, 4),
                    field("z", 20, 1),
                ],
                declaration: false,
                expanded: true,
            },
            base("int", 4, Enc::Signed),
            Ty::Array {
                name: "char[8]".into(),
                elem: 3,
                count: Some(8),
            },
            base("char", 1, Enc::SChar),
            Ty::Record {
                name: "struct inner".into(),
                union: false,
                size: Some(4),
                fields: vec![field("x", 0, 1)],
                declaration: false,
                expanded: true,
            },
        ]);
        let mut m = Mem::new();
        let at = 0x2000 - 16;
        m.put(at, &1i32.to_le_bytes());
        m.put(at + 4, &2i32.to_le_bytes());
        m.put(at + 8, b"abc\0\0\0\0\0");
        let r = render(&g, 0, at, &Budget::DEFAULT, &m);
        assert_eq!(
            r.text,
            r#"{a = 1, b = 2, s = "abc\000\000\000\000", in = {x = <unreadable>}, z = <unreadable>}"#
        );
        assert!(!r.unreadable);
        assert_eq!(r.bytes_read, 16);
        // Nothing readable at all is still unreadable as a whole.
        let r = render(&g, 0, 0x9000, &Budget::DEFAULT, &m);
        assert_eq!(r.text, "<unreadable at 0x9000>");
        assert!(r.unreadable);
    }

    #[test]
    fn a_string_into_unmapped_memory_says_where_it_stopped() {
        let g = graph(vec![
            Ty::Pointer {
                name: "char *".into(),
                target: Some(1),
            },
            base("char", 1, Enc::SChar),
        ]);
        let mut m = Mem::new();
        // Five characters and no NUL before the page ends.
        m.put(0x1000, &0x2ffbu64.to_le_bytes());
        m.put(0x2ffb, b"hello");
        let r = render(&g, 0, 0x1000, &Budget::DEFAULT, &m);
        assert_eq!(r.text, r#"0x2ffb "hello" <unreadable after 5 bytes>"#);
        assert!(r.truncated_by.is_empty(), "{:?}", r.truncated_by);
        // The string budget is still the string budget.
        m.put(0x3000 - 64, &[b'x'; 64]);
        m.put(0x1100, &(0x3000u64 - 64).to_le_bytes());
        let short = Budget {
            max_string: 4,
            ..Budget::DEFAULT
        };
        let r = render(&g, 0, 0x1100, &short, &m);
        assert_eq!(r.text, r#"0x2fc0 "xxxx"..."#);
        assert_eq!(r.truncated_by, vec!["string"]);
    }

    #[test]
    fn base_classes_do_not_use_up_the_depth() {
        // struct leaf : mid { int l; }; struct mid : base { int m; }; struct base { int b; }
        let rec = |name: &str, size: u64, fields: Vec<Field>| Ty::Record {
            name: name.into(),
            union: false,
            size: Some(size),
            fields,
            declaration: false,
            expanded: true,
        };
        let based = |name: &str, ty: TyId| Field {
            base: true,
            ..field(name, 0, ty)
        };
        let g = graph(vec![
            rec("leaf", 12, vec![based("mid", 1), field("l", 8, 3)]),
            rec("mid", 8, vec![based("base", 2), field("m", 4, 3)]),
            rec("base", 4, vec![field("b", 0, 3)]),
            base("int", 4, Enc::Signed),
        ]);
        let mut m = Mem::new();
        for (i, v) in [1i32, 2, 3].iter().enumerate() {
            m.put(0x1000 + 4 * i as u64, &v.to_le_bytes());
        }
        let one = Budget {
            depth: 1,
            ..Budget::DEFAULT
        };
        let r = render(&g, 0, 0x1000, &one, &m);
        assert_eq!(r.text, "{<mid> = {<base> = {b = 1}, m = 2}, l = 3}");
        assert!(r.truncated_by.is_empty(), "{:?}", r.truncated_by);
    }

    #[test]
    fn an_enum_held_in_a_register_reads_by_name() {
        let vals = |v: &[(&str, i64)]| v.iter().map(|(n, x)| (n.to_string(), *x)).collect();
        let g = graph(vec![
            Ty::Enum {
                name: "enum color".into(),
                size: 4,
                signed: false,
                values: vals(&[("RED", 0), ("BLUE", 2)]),
            },
            Ty::Enum {
                name: "enum delta".into(),
                size: 1,
                signed: true,
                values: vals(&[("DOWN", -1), ("UP", 1)]),
            },
            base("int", 4, Enc::Signed),
        ]);
        // The register's upper bits are not the enum's.
        assert_eq!(
            enum_value_text(&g, 0, 0xdead_0000_0000_0002).as_deref(),
            Some("BLUE")
        );
        assert_eq!(enum_value_text(&g, 1, 0xff).as_deref(), Some("DOWN"));
        assert_eq!(enum_value_text(&g, 2, 5), None);
    }
}
