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
        let bytes = self.t.read(addr, n)?;
        self.bytes_read += n;
        Some(bytes)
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
        if scalar && bytes.len() < size {
            self.out.push_str("<max_bytes>");
            self.cuts.insert("max_bytes");
            return;
        }
        match &self.g.tys[id] {
            Ty::Base { size, enc, .. } => {
                let s = base_text(&bytes[..*size as usize], *enc);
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
            } else {
                self.out.push_str(&format!("{name} = "));
            }
            if let Some(bits) = f.bit_size {
                match f.bit_offset {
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
        if !ended {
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

fn base_text(b: &[u8], enc: Enc) -> String {
    let raw = le(b);
    let n = b.len() as u64;
    match enc {
        Enc::Bool => match raw {
            0 => "false".into(),
            1 => "true".into(),
            v => v.to_string(),
        },
        Enc::Float => match n {
            4 => format!("{}", f32::from_bits(raw as u32)),
            8 => format!("{}", f64::from_bits(raw)),
            _ => format!("<{}-byte float>", n),
        },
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

fn hex_be(b: &[u8]) -> String {
    b.iter().rev().map(|x| format!("{x:02x}")).collect()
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
        if !names.is_empty() {
            if rest != 0 {
                names.push(format!("unknown: 0x{rest:x}"));
            }
            return format!("({})", names.join(" | "));
        }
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
        assert_eq!(enum_text(4, &flags), "4");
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
}
