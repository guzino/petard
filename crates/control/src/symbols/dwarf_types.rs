// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A DWARF type as a graph (#445): structs, unions, arrays, pointers, enums with their
//! enumerators, base types, typedefs and function types, with every reference followed
//! through [`resolve_ref`] (`DW_FORM_ref_addr`, type units). Self-referential types
//! (`struct node { struct node *next; }`) are cycles in the graph, not infinite trees.
//! `print_value` renders values over it (`crate::value_render`).

use super::{
    array_counts, data_bit_offset, describe_type, die_name, in_types, member_location, resolve_ref,
    signature_target, unit_at, with_dwarf, Reader,
};
use anyhow::{anyhow, Result};
use gimli::{Reader as _, Section as _};
use std::collections::HashMap;

/// Index of a type in [`TypeGraph::tys`].
pub type TyId = usize;

/// Most types one graph holds; past it a type reads as [`Ty::Opaque`].
const MAX_NODES: usize = 4096;
/// Deepest chain of type references followed while building.
const MAX_CHAIN: usize = 64;

/// How a base type's bytes read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enc {
    Signed,
    Unsigned,
    Float,
    Bool,
    /// `char`, `signed char`: a number and its character.
    SChar,
    /// `unsigned char`, `char8_t`.
    UChar,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    /// `None` for an anonymous struct or union member, whose fields read as the outer's.
    pub name: Option<String>,
    /// Bytes from the start of the record; `None` when DWARF does not place it simply.
    pub offset: Option<u64>,
    pub bit_size: Option<u64>,
    /// A bitfield's first bit from the start of the record (little-endian bit order).
    pub bit_offset: Option<u64>,
    /// A C++ base class subobject.
    pub base: bool,
    pub ty: TyId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ty {
    Base {
        name: String,
        size: u64,
        enc: Enc,
    },
    /// Pointers and references; `target` `None` is `void *`.
    Pointer {
        name: String,
        target: Option<TyId>,
    },
    Record {
        name: String,
        union: bool,
        size: Option<u64>,
        fields: Vec<Field>,
        /// Only declared here (an incomplete type): its fields are unknown.
        declaration: bool,
        /// Its fields were read: a record nested deeper than the graph was built for
        /// (`graph_for_name`'s `depth`) has none, and renders as `{...}`.
        expanded: bool,
    },
    /// `count` `None`: a flexible array member or `T[]`.
    Array {
        name: String,
        elem: TyId,
        count: Option<u64>,
    },
    Enum {
        name: String,
        size: u64,
        signed: bool,
        values: Vec<(String, i64)>,
    },
    /// Typedefs and qualifiers (`const`, `volatile`, ...): read as `target`.
    Alias {
        name: String,
        target: Option<TyId>,
    },
    Func {
        name: String,
    },
    Opaque {
        name: String,
        size: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeGraph {
    pub tys: Vec<Ty>,
    pub root: TyId,
    /// The graph hit `MAX_NODES`: some types read as opaque.
    pub capped: bool,
}

impl TypeGraph {
    pub fn name(&self, id: TyId) -> &str {
        match &self.tys[id] {
            Ty::Base { name, .. }
            | Ty::Pointer { name, .. }
            | Ty::Record { name, .. }
            | Ty::Array { name, .. }
            | Ty::Enum { name, .. }
            | Ty::Alias { name, .. }
            | Ty::Func { name }
            | Ty::Opaque { name, .. } => name,
        }
    }

    /// `id` with typedefs and qualifiers followed; `None` for `void`.
    pub fn strip(&self, mut id: TyId) -> Option<TyId> {
        for _ in 0..MAX_CHAIN {
            match &self.tys[id] {
                Ty::Alias { target, .. } => id = (*target)?,
                _ => return Some(id),
            }
        }
        Some(id)
    }

    /// Byte size; `None` for void, functions, flexible arrays and unknown types.
    pub fn size(&self, id: TyId) -> Option<u64> {
        let id = self.strip(id)?;
        match &self.tys[id] {
            Ty::Base { size, .. } | Ty::Enum { size, .. } => Some(*size),
            Ty::Pointer { .. } => Some(8),
            Ty::Record { size, .. } | Ty::Opaque { size, .. } => *size,
            Ty::Array { elem, count, .. } => self.size(*elem)?.checked_mul((*count)?),
            Ty::Alias { .. } | Ty::Func { .. } => None,
        }
    }

    /// Whether `id` is a one-byte character type (`char`, `signed char`, `unsigned char`).
    pub fn is_char(&self, id: TyId) -> bool {
        matches!(
            self.strip(id).map(|i| &self.tys[i]),
            Some(Ty::Base {
                size: 1,
                enc: Enc::SChar | Enc::UChar,
                ..
            })
        )
    }

    /// The type of member `path` (`hdr.len`) of record `id`, through anonymous members;
    /// `None` when a step is not a named field (or is a base class).
    pub fn member_type(&self, id: TyId, path: &str) -> Option<TyId> {
        fn find(g: &TypeGraph, id: TyId, name: &str, nest: usize) -> Option<TyId> {
            let Ty::Record { fields, .. } = &g.tys[g.strip(id)?] else {
                return None;
            };
            for f in fields {
                match &f.name {
                    Some(n) if n == name && !f.base => return Some(f.ty),
                    None if nest < 8 => {
                        if let Some(t) = find(g, f.ty, name, nest + 1) {
                            return Some(t);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        path.split('.')
            .try_fold(id, |at, step| find(self, at, step, 0))
    }

    /// Whether a value of `id` reads better as text than as a number: an enum, a
    /// character array or a `char *`.
    pub fn reads_as_text(&self, id: TyId) -> bool {
        match self.strip(id).map(|i| &self.tys[i]) {
            Some(Ty::Enum { .. }) => true,
            Some(Ty::Array { elem, .. }) => self.is_char(*elem),
            Some(Ty::Pointer {
                target: Some(t), ..
            }) => self.is_char(*t),
            _ => false,
        }
    }

    fn push(&mut self, ty: Ty) -> TyId {
        self.tys.push(ty);
        self.tys.len() - 1
    }

    /// `T *` over `target`, added to the graph.
    fn pointer_to(&mut self, target: TyId) -> TyId {
        let name = format!("{} *", self.name(target));
        self.push(Ty::Pointer {
            name,
            target: Some(target),
        })
    }

    /// `T[n]` over `elem`, added to the graph.
    fn array_of(&mut self, elem: TyId, count: Option<u64>) -> TyId {
        let n = count.map(|c| c.to_string()).unwrap_or_default();
        let name = format!("{}[{n}]", self.name(elem));
        self.push(Ty::Array { name, elem, count })
    }
}

struct Builder<'d, 'a> {
    dwarf: &'d gimli::Dwarf<Reader<'a>>,
    g: TypeGraph,
    /// Each type built, and the record nesting level it was built at.
    memo: HashMap<TypeDie, (TyId, usize)>,
    /// Records nested inside the one being built now.
    level: usize,
    /// Records at levels past this are left unexpanded: a C++ class reaches much of
    /// the standard library through its members, and only what a rendering at the
    /// requested depth can show is read.
    limit: usize,
}

fn unit_key(unit: &gimli::Unit<Reader<'_>>, off: gimli::UnitOffset) -> TypeDie {
    (in_types(unit), unit.header.offset().0, off.0)
}

impl<'d, 'a> Builder<'d, 'a> {
    fn new(dwarf: &'d gimli::Dwarf<Reader<'a>>, depth: usize) -> Self {
        Self {
            dwarf,
            g: TypeGraph {
                tys: Vec::new(),
                root: 0,
                capped: false,
            },
            memo: HashMap::new(),
            level: 0,
            limit: depth,
        }
    }

    /// The type a DIE's `DW_AT_type` names, built; `None` when it has none (`void`).
    fn type_of(
        &mut self,
        unit: &gimli::Unit<Reader<'a>>,
        die: &gimli::DebuggingInformationEntry<Reader<'a>>,
        chain: usize,
    ) -> Option<TyId> {
        let v = die.attr_value(gimli::DW_AT_type)?;
        Some(match resolve_ref(self.dwarf, unit, v) {
            Some((None, o)) => self.build(unit, o, chain + 1),
            Some((Some(other), o)) => self.build(&other, o, chain + 1),
            None => self.g.push(Ty::Opaque {
                name: "?".into(),
                size: None,
            }),
        })
    }

    fn build(
        &mut self,
        unit: &gimli::Unit<Reader<'a>>,
        off: gimli::UnitOffset,
        chain: usize,
    ) -> TyId {
        let key = unit_key(unit, off);
        // A type built at this level or a shallower one has all a rendering here can
        // show; one built deeper may have unexpanded records, and is built again.
        if let Some(&(id, at)) = self.memo.get(&key) {
            if at <= self.level {
                return id;
            }
        }
        if chain > MAX_CHAIN || self.g.tys.len() >= MAX_NODES {
            self.g.capped = true;
            return self.g.push(Ty::Opaque {
                name: "?".into(),
                size: None,
            });
        }
        if let Some((tu, to)) = signature_target(self.dwarf, unit, off) {
            let id = self.build(&tu, to, chain + 1);
            self.memo.insert(key, (id, self.level));
            return id;
        }
        let Ok(die) = unit.entry(off) else {
            return self.g.push(Ty::Opaque {
                name: "?".into(),
                size: None,
            });
        };
        let (name, size) = describe_type(self.dwarf, unit, off, 0);
        // A placeholder first, so a type that refers back to itself finds its id.
        let id = self.g.push(Ty::Opaque {
            name: name.clone(),
            size,
        });
        self.memo.insert(key, (id, self.level));
        let ty = match die.tag() {
            gimli::DW_TAG_base_type => {
                let enc = match die.attr_value(gimli::DW_AT_encoding) {
                    Some(gimli::AttributeValue::Encoding(e)) => match e {
                        gimli::DW_ATE_signed => Enc::Signed,
                        gimli::DW_ATE_unsigned | gimli::DW_ATE_UTF => Enc::Unsigned,
                        gimli::DW_ATE_float => Enc::Float,
                        gimli::DW_ATE_boolean => Enc::Bool,
                        gimli::DW_ATE_signed_char => Enc::SChar,
                        gimli::DW_ATE_unsigned_char => Enc::UChar,
                        _ => Enc::Other,
                    },
                    _ => Enc::Other,
                };
                Ty::Base {
                    name,
                    size: size.unwrap_or(0),
                    enc,
                }
            }
            gimli::DW_TAG_pointer_type
            | gimli::DW_TAG_reference_type
            | gimli::DW_TAG_rvalue_reference_type => Ty::Pointer {
                name,
                target: self.type_of(unit, &die, chain),
            },
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_restrict_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_shared_type
            | gimli::DW_TAG_immutable_type => Ty::Alias {
                name,
                target: self.type_of(unit, &die, chain),
            },
            gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type => {
                let declaration = die.attr_value(gimli::DW_AT_declaration).is_some();
                let expanded = self.level <= self.limit;
                let fields = if expanded {
                    self.level += 1;
                    let fields = self.fields(unit, off, chain);
                    self.level -= 1;
                    fields
                } else {
                    Vec::new()
                };
                Ty::Record {
                    name,
                    union: die.tag() == gimli::DW_TAG_union_type,
                    size,
                    fields,
                    declaration,
                    expanded,
                }
            }
            gimli::DW_TAG_array_type => {
                let elem = self.type_of(unit, &die, chain).unwrap_or_else(|| {
                    self.g.push(Ty::Opaque {
                        name: "?".into(),
                        size: None,
                    })
                });
                // One subrange per dimension, outermost first: build from the innermost.
                let counts = array_counts(unit, off);
                let mut inner = elem;
                for c in counts.iter().skip(1).rev() {
                    inner = self.g.array_of(inner, *c);
                }
                Ty::Array {
                    name,
                    elem: inner,
                    count: counts[0],
                }
            }
            gimli::DW_TAG_enumeration_type => {
                let under = self.type_of(unit, &die, chain);
                let values = enumerators(self.dwarf, unit, off);
                let signed = match under.and_then(|u| self.g.strip(u)).map(|u| &self.g.tys[u]) {
                    Some(Ty::Base { enc, .. }) => matches!(enc, Enc::Signed | Enc::SChar),
                    _ => values.iter().any(|(_, v)| *v < 0),
                };
                let size = size.unwrap_or(4);
                let values = values
                    .into_iter()
                    .map(|(n, v)| {
                        (
                            n,
                            if signed {
                                sign_extend(v as u64, size)
                            } else {
                                v
                            },
                        )
                    })
                    .collect();
                Ty::Enum {
                    name,
                    size,
                    signed,
                    values,
                }
            }
            gimli::DW_TAG_subroutine_type => Ty::Func { name },
            _ => Ty::Opaque { name, size },
        };
        self.g.tys[id] = ty;
        id
    }

    /// Members and base classes of the record at `off`.
    fn fields(
        &mut self,
        unit: &gimli::Unit<Reader<'a>>,
        off: gimli::UnitOffset,
        chain: usize,
    ) -> Vec<Field> {
        let mut found = Vec::new();
        let Ok(mut tree) = unit.entries_tree(Some(off)) else {
            return found;
        };
        let Ok(root) = tree.root() else {
            return found;
        };
        let mut kids = root.children();
        // Collect first: building member types walks other DIEs.
        let mut members = Vec::new();
        while let Ok(Some(k)) = kids.next() {
            let e = k.entry();
            if matches!(e.tag(), gimli::DW_TAG_member | gimli::DW_TAG_inheritance) {
                members.push(e.clone());
            }
        }
        let little = self.dwarf.debug_info.reader().endian() == gimli::RunTimeEndian::Little;
        for e in members {
            // C++ static data members are declarations without a place in the object.
            if e.tag() == gimli::DW_TAG_member
                && e.attr_value(gimli::DW_AT_declaration).is_some()
                && e.attr_value(gimli::DW_AT_data_member_location).is_none()
            {
                continue;
            }
            let Some(ty) = self.type_of(unit, &e, chain) else {
                continue;
            };
            let base = e.tag() == gimli::DW_TAG_inheritance;
            let name = if base {
                Some(self.g.name(ty).to_string())
            } else {
                die_name(self.dwarf, unit, &e)
            };
            let bit_size = e
                .attr_value(gimli::DW_AT_bit_size)
                .and_then(|v| v.udata_value());
            let location = member_location(&e, unit.encoding());
            let (offset, bit_offset) = match bit_size {
                Some(bits) => {
                    let at = data_bit_offset(&e, little, location, self.g.size(ty), bits);
                    (None, at)
                }
                None => (location, None),
            };
            found.push(Field {
                name,
                offset,
                bit_size,
                bit_offset,
                base,
                ty,
            });
        }
        found
    }
}

fn sign_extend(v: u64, size: u64) -> i64 {
    if size == 0 || size >= 8 {
        return v as i64;
    }
    let shift = 64 - 8 * size as u32;
    ((v << shift) as i64) >> shift
}

/// The enumerators of the enum at `off`, values as written.
fn enumerators(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    off: gimli::UnitOffset,
) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    let Ok(mut tree) = unit.entries_tree(Some(off)) else {
        return out;
    };
    let Ok(root) = tree.root() else {
        return out;
    };
    let mut kids = root.children();
    while let Ok(Some(k)) = kids.next() {
        let e = k.entry();
        if e.tag() != gimli::DW_TAG_enumerator {
            continue;
        }
        let Some(name) = die_name(dwarf, unit, e) else {
            continue;
        };
        let value = match e.attr_value(gimli::DW_AT_const_value) {
            Some(gimli::AttributeValue::Sdata(v)) => v,
            Some(gimli::AttributeValue::Udata(v)) => v as i64,
            Some(v) => match v.udata_value() {
                Some(u) => u as i64,
                None => continue,
            },
            None => continue,
        };
        out.push((name, value));
    }
    out
}

/// A requested type spelling: a name with `struct` / `union` / `enum` / `class` or
/// none, then `*`s and `[N]` bounds (`struct obj`, `char *`, `int[40]`, `node_t *[2]`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Spelling {
    tag: Option<&'static str>,
    name: String,
    pointers: usize,
    dims: Vec<Option<u64>>,
}

fn parse_spelling(s: &str) -> Result<Spelling> {
    let mut rest = s.trim();
    let mut dims_rev = Vec::new();
    let mut pointers = 0;
    loop {
        rest = rest.trim_end();
        if let Some(r) = rest.strip_suffix('*') {
            pointers += 1;
            rest = r;
        } else if let Some(r) = rest.strip_suffix(']') {
            // Read from the right, `T *[4]` meets its bound first: a bound after a `*`
            // (`int[2] *`) is not a C spelling.
            if pointers > 0 {
                return Err(anyhow!(
                    "type {s:?}: give pointers before array bounds (`T *[4]`, an array of pointers)"
                ));
            }
            let open = r
                .rfind('[')
                .ok_or_else(|| anyhow!("type {s:?}: unbalanced ["))?;
            let n = r[open + 1..].trim();
            dims_rev.push(if n.is_empty() {
                None
            } else {
                Some(
                    n.parse::<u64>()
                        .map_err(|_| anyhow!("type {s:?}: array bound {n:?} is not a number"))?,
                )
            });
            rest = &r[..open];
        } else {
            break;
        }
    }
    let mut words: Vec<&str> = rest
        .split_whitespace()
        .filter(|w| !matches!(*w, "const" | "volatile" | "restrict"))
        .collect();
    let tag = match words.first().copied() {
        Some("struct") => Some("struct"),
        Some("union") => Some("union"),
        Some("enum") => Some("enum"),
        Some("class") => Some("class"),
        _ => None,
    };
    if tag.is_some() {
        words.remove(0);
    }
    if words.is_empty() {
        return Err(anyhow!("type {s:?} names no type"));
    }
    dims_rev.reverse();
    Ok(Spelling {
        tag,
        name: words.join(" "),
        pointers,
        dims: dims_rev,
    })
}

fn tag_matches(want: Option<&str>, tag: gimli::DwTag) -> bool {
    match want {
        Some("struct") | Some("class") => {
            matches!(tag, gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type)
        }
        Some("union") => tag == gimli::DW_TAG_union_type,
        Some("enum") => tag == gimli::DW_TAG_enumeration_type,
        _ => matches!(
            tag,
            gimli::DW_TAG_base_type
                | gimli::DW_TAG_typedef
                | gimli::DW_TAG_structure_type
                | gimli::DW_TAG_class_type
                | gimli::DW_TAG_union_type
                | gimli::DW_TAG_enumeration_type
        ),
    }
}

/// The type `spelling` names in the DWARF of `path`, as a graph with records expanded
/// `depth` levels deep. A name defined with different sizes in several units is refused
/// as ambiguous.
pub fn graph_for_name(path: &str, spelling: &str, depth: usize) -> Result<TypeGraph> {
    let sp = parse_spelling(spelling)?;
    regular_file(path)?;
    with_dwarf(path, |dwarf| {
        let mut found: Option<(gimli::UnitHeader<Reader<'_>>, gimli::UnitOffset)> = None;
        let mut sizes: Vec<Option<u64>> = Vec::new();
        let mut headers = dwarf.units();
        while let Some(h) = headers.next()? {
            let unit = dwarf.unit(h)?;
            let mut entries = unit.entries();
            while let Some(e) = entries.next_dfs()? {
                if !tag_matches(sp.tag, e.tag()) || e.attr_value(gimli::DW_AT_declaration).is_some()
                {
                    continue;
                }
                if die_name(dwarf, &unit, e).as_deref() != Some(sp.name.as_str()) {
                    continue;
                }
                let size = e.attr_value(gimli::DW_AT_byte_size).and_then(|v| v.udata_value());
                if !sizes.contains(&size) {
                    sizes.push(size);
                }
                if found.is_none() {
                    found = Some((h, e.offset()));
                }
            }
        }
        let Some((h, off)) = found else {
            return Ok(None);
        };
        // Typedefs carry no size of their own: only differing sized definitions count.
        let sized: Vec<u64> = sizes.iter().flatten().copied().collect();
        if sized.len() > 1 {
            return Ok(Some(Err(anyhow!(
                "type `{spelling}` has {} definitions of different sizes ({}) in the DWARF of {path}",
                sized.len(),
                sized
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))));
        }
        let unit = dwarf.unit(h)?;
        let mut b = Builder::new(dwarf, depth);
        let mut root = b.build(&unit, off, 0);
        for _ in 0..sp.pointers {
            root = b.g.pointer_to(root);
        }
        for d in sp.dims.iter().rev() {
            root = b.g.array_of(root, *d);
        }
        b.g.root = root;
        Ok(Some(Ok(b.g)))
    })?
    .ok_or_else(|| anyhow!("no type `{spelling}` in the DWARF of {path} (built with -g?)"))?
}

/// The type of the global or static variable `name` in the DWARF of `path`, records
/// expanded `depth` levels deep.
pub fn graph_for_variable(path: &str, name: &str, depth: usize) -> Result<Option<TypeGraph>> {
    regular_file(path)?;
    with_dwarf(path, |dwarf| {
        let mut headers = dwarf.units();
        while let Some(h) = headers.next()? {
            let unit = dwarf.unit(h)?;
            let mut entries = unit.entries();
            while let Some(e) = entries.next_dfs()? {
                // Unit-level variables only: locals are frame_locals'.
                if e.depth() != 1 || e.tag() != gimli::DW_TAG_variable {
                    continue;
                }
                if e.attr_value(gimli::DW_AT_location).is_none() {
                    continue;
                }
                let own = die_name(dwarf, &unit, e);
                let (named, typed) = match e.attr_value(gimli::DW_AT_specification) {
                    // A definition of a declared variable: name and type are on the
                    // declaration.
                    Some(v) => match resolve_ref(dwarf, &unit, v) {
                        Some((None, o)) => match unit.entry(o) {
                            Ok(d) => (own.or_else(|| die_name(dwarf, &unit, &d)), Some(d)),
                            Err(_) => (own, None),
                        },
                        _ => (own, None),
                    },
                    None => (own, None),
                };
                if named.as_deref() != Some(name) {
                    continue;
                }
                let source = typed.unwrap_or_else(|| e.clone());
                let mut b = Builder::new(dwarf, depth);
                let Some(root) = b.type_of(&unit, &source, 0) else {
                    continue;
                };
                b.g.root = root;
                return Ok(Some(b.g));
            }
        }
        Ok(None)
    })
}

/// Refuses a path that is no longer a regular file (a FIFO swapped in at a binary's
/// path, #744), whose open would block the tracer until a writer came.
fn regular_file(path: &str) -> Result<()> {
    let meta = std::fs::metadata(path).map_err(|e| anyhow!("{path}: {e}"))?;
    if !meta.is_file() {
        return Err(anyhow!("{path} is not a regular file"));
    }
    Ok(())
}

/// Where a type DIE is: in `.debug_types` (DWARF 4 type units) or `.debug_info`, its
/// unit's offset in that section and its offset in the unit.
pub type TypeDie = (bool, usize, usize);

/// The types at `dies` ([`super::FrameVar::type_die`]), one graph each, from one read of
/// the DWARF of `path`, records expanded `depth` levels deep; a place with no unit is
/// left out.
pub fn graphs_at(
    path: &str,
    dies: &[TypeDie],
    depth: usize,
) -> Result<HashMap<TypeDie, TypeGraph>> {
    if dies.is_empty() {
        return Ok(HashMap::new());
    }
    regular_file(path)?;
    Ok(with_dwarf(path, |dwarf| {
        let mut out = HashMap::new();
        for &die in dies {
            if out.contains_key(&die) {
                continue;
            }
            let (types, unit_at_off, off) = die;
            let Some(unit) = unit_at(dwarf, types, unit_at_off) else {
                continue;
            };
            let mut b = Builder::new(dwarf, depth);
            b.g.root = b.build(&unit, gimli::UnitOffset(off), 0);
            out.insert(die, b.g);
        }
        Ok(Some(out))
    })?
    .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_parse() {
        let sp = parse_spelling("struct obj").unwrap();
        assert_eq!(
            (sp.tag, sp.name.as_str(), sp.pointers),
            (Some("struct"), "obj", 0)
        );
        let sp = parse_spelling("const char *").unwrap();
        assert_eq!((sp.tag, sp.name.as_str(), sp.pointers), (None, "char", 1));
        let sp = parse_spelling("unsigned int[2][3]").unwrap();
        assert_eq!(sp.name, "unsigned int");
        assert_eq!(sp.dims, [Some(2), Some(3)]);
        let sp = parse_spelling("struct node *[4]").unwrap();
        assert_eq!((sp.pointers, sp.dims.clone()), (1, vec![Some(4)]));
        assert!(parse_spelling("int[2] *").is_err());
        assert!(parse_spelling("struct").is_err());
        assert!(parse_spelling("int[x]").is_err());
    }

    #[test]
    fn sizes_follow_aliases_and_arrays() {
        let mut g = TypeGraph {
            tys: vec![Ty::Base {
                name: "int".into(),
                size: 4,
                enc: Enc::Signed,
            }],
            root: 0,
            capped: false,
        };
        let td = g.push(Ty::Alias {
            name: "myint".into(),
            target: Some(0),
        });
        let arr = g.array_of(td, Some(3));
        let flex = g.array_of(0, None);
        let p = g.pointer_to(arr);
        assert_eq!(g.size(arr), Some(12));
        assert_eq!(g.name(arr), "myint[3]");
        assert_eq!(g.size(flex), None);
        assert_eq!(g.size(p), Some(8));
        assert_eq!(g.name(p), "myint[3] *");
        assert_eq!(sign_extend(0xffff_fffe, 4), -2);
    }
}
