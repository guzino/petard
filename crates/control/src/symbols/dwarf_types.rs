// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A DWARF type as a graph (#445): structs, unions, arrays, pointers, enums with their
//! enumerators, base types, typedefs and function types, with every reference followed
//! through [`resolve_ref`] (`DW_FORM_ref_addr`, type units). Self-referential types
//! (`struct node { struct node *next; }`) are cycles in the graph, not infinite trees.
//! `print_value` renders values over it (`crate::value_render`).

use super::{
    array_counts, base_type_key, data_bit_offset, describe_type, die_name, head_hash, in_types,
    last_component, member_location, outside_arguments, qualified_name, resolve_ref,
    signature_target, unit_at, var_location, with_dwarf, NamedTypeAt, OpenDwarf, Reader,
    VarLocation,
};
use anyhow::{anyhow, Result};
use gimli::{Reader as _, Section as _};
use std::collections::{HashMap, HashSet};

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

    /// `T[n]` over `elem`, added to the graph. An array of arrays is named as C spells
    /// it, the new (outer) bound first: `int[2][3]` is two `int[3]`.
    fn array_of(&mut self, elem: TyId, count: Option<u64>) -> TyId {
        let n = count.map(|c| c.to_string()).unwrap_or_default();
        let name = array_name(self.name(elem), &n);
        self.push(Ty::Array { name, elem, count })
    }
}

/// `elem` with the bound `[n]` before its own trailing bounds (`int[3]` -> `int[n][3]`).
fn array_name(elem: &str, n: &str) -> String {
    let mut base = elem.trim_end();
    while base.ends_with(']') {
        match base.rfind('[') {
            Some(open) => base = base[..open].trim_end(),
            None => break,
        }
    }
    format!("{base}[{n}]{}", &elem.trim_end()[base.len()..])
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
            let base = e.tag() == gimli::DW_TAG_inheritance;
            // A base class subobject is part of this record, not nested in it: it is
            // built (and rendered) at the record's own level, so `std::vector`'s
            // `_Vector_base` chain does not use up the depth.
            let level = self.level;
            if base {
                self.level = self.level.saturating_sub(1);
            }
            let ty = self.type_of(unit, &e, chain);
            self.level = level;
            let Some(ty) = ty else {
                continue;
            };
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

/// One type DIE a spelled name may mean: where it is, its scoped name and byte size.
struct Candidate {
    in_types: bool,
    unit: usize,
    die: gimli::UnitOffset,
    scoped: String,
    size: Option<u64>,
}

/// Spaces dropped, for comparing names as gcc and clang space them (`a<int, 2>`).
fn compact(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether a DIE named `own` (scoped `scoped`) is the one `want` names: a scoped request
/// (`ns::Derived`) by its scoped name, any other by its own; base types by
/// [`base_type_key`].
fn name_answers(want: &str, base: bool, own: &str, scoped: &str) -> bool {
    if base {
        return base_type_key(own) == base_type_key(want);
    }
    if outside_arguments(want).contains("::") {
        compact(scoped) == compact(want)
    } else {
        compact(own) == compact(want)
    }
}

#[cfg(test)]
thread_local! {
    /// Lookups on this thread that walked every DIE, so a test can tell an indexed one.
    static FULL_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_full_walk() {
    #[cfg(test)]
    FULL_WALKS.with(|n| n.set(n.get() + 1));
}

/// The type DIEs `sp` may mean: through the file's cached [`TypeNameIndex`] when the
/// bytes read have a known identity (#445: a lookup then touches only the DIEs of that
/// name), else by walking every unit.
fn candidates(dwarf: &gimli::Dwarf<Reader<'_>>, sp: &Spelling) -> Result<Vec<Candidate>> {
    let want = sp.name.trim_start_matches("::");
    let index = OpenDwarf::type_names(dwarf).filter(|i| i.complete);
    let Some(index) = index else {
        note_full_walk();
        return candidates_walked(dwarf, sp, want);
    };
    let head = head_hash(last_component(want));
    let mut places: Vec<NamedTypeAt> = Vec::new();
    if matches!(sp.tag, None | Some("struct" | "class" | "union")) {
        places.extend_from_slice(index.named(last_component(want)));
    }
    if matches!(sp.tag, None | Some("enum")) {
        places.extend(index.enums.get(&head).into_iter().flatten().copied());
    }
    if sp.tag.is_none() {
        places.extend(index.bases.get(base_type_key(want).as_str()).copied());
    }
    places.sort_by_key(|a| (a.in_types, a.unit, a.die.0));
    let mut units: HashMap<(bool, usize), Option<gimli::Unit<Reader<'_>>>> = HashMap::new();
    let mut found = Vec::new();
    for at in places {
        let unit = units
            .entry((at.in_types, at.unit))
            .or_insert_with(|| index.unit_at(dwarf, at.in_types, at.unit));
        let Some(unit) = unit.as_ref() else {
            continue;
        };
        let Ok(e) = unit.entry(at.die) else {
            continue;
        };
        if !tag_matches(sp.tag, e.tag()) {
            continue;
        }
        let Some(own) = die_name(dwarf, unit, &e) else {
            continue;
        };
        let base = e.tag() == gimli::DW_TAG_base_type;
        let scoped = match base {
            true => own.clone(),
            false => index.full_name(at.step).unwrap_or_else(|| own.clone()),
        };
        if !name_answers(want, base, &own, &scoped) {
            continue;
        }
        found.push(Candidate {
            in_types: at.in_types,
            unit: at.unit,
            die: at.die,
            scoped,
            size: e
                .attr_value(gimli::DW_AT_byte_size)
                .and_then(|v| v.udata_value()),
        });
    }
    Ok(found)
}

/// [`candidates`] by walking every unit of `.debug_info`.
fn candidates_walked(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    sp: &Spelling,
    want: &str,
) -> Result<Vec<Candidate>> {
    let mut found = Vec::new();
    let mut headers = dwarf.units();
    while let Some(h) = headers.next()? {
        let unit_off = h.offset().0;
        let unit = dwarf.unit(h)?;
        let mut entries = unit.entries();
        while let Some(e) = entries.next_dfs()? {
            if !tag_matches(sp.tag, e.tag()) || e.attr_value(gimli::DW_AT_declaration).is_some() {
                continue;
            }
            let Some(own) = die_name(dwarf, &unit, e) else {
                continue;
            };
            let base = e.tag() == gimli::DW_TAG_base_type;
            // The scoped name only for a DIE whose own name is the request's last part.
            if !base && compact(&own) != compact(last_component(want)) {
                continue;
            }
            let scoped = match base {
                true => own.clone(),
                false => qualified_name(dwarf, &unit, e.offset())
                    .map(|q| q.trim_start_matches("::").to_string())
                    .unwrap_or_else(|| own.clone()),
            };
            if !name_answers(want, base, &own, &scoped) {
                continue;
            }
            found.push(Candidate {
                in_types: false,
                unit: unit_off,
                die: e.offset(),
                scoped,
                size: e
                    .attr_value(gimli::DW_AT_byte_size)
                    .and_then(|v| v.udata_value()),
            });
        }
    }
    Ok(found)
}

/// The type `spelling` names in the DWARF of `path`, as a graph with records expanded
/// `depth` levels deep. A name several scoped types answer to (`Node` for `a::Node` and
/// `b::Node`), or defined with different sizes in several units, is refused as
/// ambiguous.
pub fn graph_for_name(path: &str, spelling: &str, depth: usize) -> Result<TypeGraph> {
    parse_spelling(spelling)?;
    regular_file(path)?;
    with_dwarf(path, |dwarf| graph_in(dwarf, spelling, depth))?
        .ok_or_else(|| anyhow!("no type `{spelling}` in the DWARF of {path} (built with -g?)"))?
        .map_err(|e| anyhow!("{e} in the DWARF of {path}"))
}

/// [`graph_for_name`] over an open DWARF: `Ok(None)` when no type has the name,
/// `Ok(Some(Err))` when several do.
pub(super) fn graph_in(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    spelling: &str,
    depth: usize,
) -> Result<Option<std::result::Result<TypeGraph, String>>> {
    let sp = parse_spelling(spelling)?;
    let found = candidates(dwarf, &sp)?;
    let Some(first) = found.first() else {
        return Ok(None);
    };
    let mut scopes: Vec<&str> = Vec::new();
    for c in &found {
        if !scopes.contains(&c.scoped.as_str()) {
            scopes.push(&c.scoped);
        }
    }
    if scopes.len() > 1 {
        let shown: Vec<&str> = scopes.iter().take(8).copied().collect();
        let more = match scopes.len() > 8 {
            true => format!(" and {} more", scopes.len() - 8),
            false => String::new(),
        };
        return Ok(Some(Err(format!(
            "type `{spelling}` is ambiguous: {}{more} (give the scoped name)",
            shown.join(", ")
        ))));
    }
    // Typedefs and type unit stubs carry no size of their own: only differing sized
    // definitions count.
    let mut sized: Vec<u64> = Vec::new();
    for s in found.iter().filter_map(|c| c.size) {
        if !sized.contains(&s) {
            sized.push(s);
        }
    }
    if sized.len() > 1 {
        return Ok(Some(Err(format!(
            "type `{spelling}` has {} definitions of different sizes ({})",
            sized.len(),
            sized
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))));
    }
    let Some(unit) = unit_at(dwarf, first.in_types, first.unit) else {
        return Ok(None);
    };
    let mut b = Builder::new(dwarf, depth);
    let mut root = b.build(&unit, first.die, 0);
    for _ in 0..sp.pointers {
        root = b.g.pointer_to(root);
    }
    for d in sp.dims.iter().rev() {
        root = b.g.array_of(root, *d);
    }
    b.g.root = root;
    Ok(Some(Ok(b.g)))
}

/// Builds the type and variable index of `path` when it is not cached yet, so the
/// [`graph_for_name`] or [`graph_for_variable`] lookup that follows finds it built (#852:
/// `print_value` and `type_layout` build it here, off the tracer thread and outside the
/// session lock, instead of holding every other tool call for the seconds a large
/// binary takes). Errors are left for that lookup to report. Not for a file changed too
/// recently for its index to be kept (#875): reading its DWARF here would only be done
/// again by the lookup.
pub fn warm_type_index(path: &str) {
    let settled_now = std::fs::metadata(path)
        .is_ok_and(|meta| super::settled(&meta, std::time::SystemTime::now()));
    if settled_now && regular_file(path).is_ok() {
        let _ = with_dwarf(path, |dwarf| Ok(OpenDwarf::type_names(dwarf).map(|_| ())));
    }
}

/// The type of the global, static or namespace-scope variable `name` (`g_obj`,
/// `ns::table`) in the DWARF of `path`, records expanded `depth` levels deep.
#[cfg(test)]
pub fn graph_for_variable(path: &str, name: &str, depth: usize) -> Result<Option<TypeGraph>> {
    graph_for_variable_at(path, name, None, depth)
}

/// [`graph_for_variable`] for the variable whose storage is at link-time address `addr`
/// when given (#876): the type comes from the DIE of the very object the address is, never
/// from another translation unit's variable of the same name. `name` is tried first; a
/// name the DWARF does not spell that way (mangled, `[abi:cxx11]`-tagged, file-qualified)
/// still finds its variable by address.
pub fn graph_for_variable_at(
    path: &str,
    name: &str,
    addr: Option<u64>,
    depth: usize,
) -> Result<Option<TypeGraph>> {
    regular_file(path)?;
    with_dwarf(path, |dwarf| {
        let want = name.trim().trim_start_matches("::");
        variable_at(dwarf, want, addr, &mut |unit, e| {
            variable_type(dwarf, unit, e, depth)
        })
    })
}

/// The name of the compilation unit defining the variable at link-time address `addr`
/// (`DW_AT_name` of its unit, as the compiler was given the source file), for a
/// file-qualified data symbol (`b.c:g_dup`, #876), and that name joined to the unit's
/// `DW_AT_comp_dir` (#881).
pub fn variable_unit_at(path: &str, addr: u64) -> Option<(String, String)> {
    regular_file(path).ok()?;
    with_dwarf(path, |dwarf| {
        variable_at(dwarf, "", Some(addr), &mut |unit, _| {
            let name = unit.name.as_ref()?.to_string_lossy().into_owned();
            let dir = unit.comp_dir.as_ref().map(|d| d.to_string_lossy());
            let joined = join_unit_path(dir.as_deref(), &name);
            Some((name, joined))
        })
    })
    .ok()
    .flatten()
}

/// The source path of each compilation unit of `path`: its `DW_AT_name`, joined to its
/// `DW_AT_comp_dir` when relative, so an absolute path names a unit compiled by a
/// relative one (#881). Empty without readable DWARF.
pub fn unit_paths(path: &str) -> Vec<String> {
    if regular_file(path).is_err() {
        return Vec::new();
    }
    with_dwarf(path, |dwarf| {
        let mut out = Vec::new();
        let mut headers = dwarf.units();
        while let Some(h) = headers.next()? {
            let Ok(unit) = dwarf.unit(h) else {
                continue;
            };
            let Some(name) = unit.name.as_ref() else {
                continue;
            };
            let name = name.to_string_lossy();
            let dir = unit.comp_dir.as_ref().map(|d| d.to_string_lossy());
            out.push(join_unit_path(dir.as_deref(), &name));
        }
        Ok(Some(out))
    })
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// `name` under `dir` when `name` is relative, without `./` steps.
fn join_unit_path(dir: Option<&str>, name: &str) -> String {
    let joined = match dir {
        Some(dir) if !name.starts_with('/') => format!("{}/{name}", dir.trim_end_matches('/')),
        _ => name.to_string(),
    };
    let mut out = joined.replace("/./", "/");
    while out.contains("/./") {
        out = out.replace("/./", "/");
    }
    out.strip_prefix("./").map(str::to_string).unwrap_or(out)
}

/// The link-time address of a variable DIE's storage: a location of one `DW_OP_addr`
/// (or `DW_OP_addrx`).
fn static_address<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
) -> Option<u64> {
    match var_location(dwarf, unit, e, 0).ok()? {
        VarLocation::Static(a) => Some(a),
        _ => None,
    }
}

/// What [`variable_at`] makes of the variable DIE it finds.
type VarFound<'f, 'a, T> = &'f mut dyn FnMut(
    &gimli::Unit<Reader<'a>>,
    &gimli::DebuggingInformationEntry<Reader<'a>>,
) -> Option<T>;

/// Whether a variable DIE is at the address looked for.
type VarAtAddr<'f, 'a> =
    &'f dyn Fn(&gimli::Unit<Reader<'a>>, &gimli::DebuggingInformationEntry<Reader<'a>>) -> bool;

/// `found` of the first unit-level variable DIE named `want` (when `addr` is given, only
/// one at that address), or else of any at `addr`: through the file's index, else by
/// walking every unit.
fn variable_at<'a, T>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    want: &str,
    addr: Option<u64>,
    found: VarFound<'_, 'a, T>,
) -> Result<Option<T>> {
    let at_addr = |unit: &gimli::Unit<Reader<'a>>,
                   e: &gimli::DebuggingInformationEntry<Reader<'a>>| {
        addr.is_none_or(|a| static_address(dwarf, unit, e) == Some(a))
    };
    let index = OpenDwarf::type_names(dwarf).filter(|i| i.complete);
    let Some(index) = index else {
        note_full_walk();
        return variable_walked(dwarf, want, addr, &at_addr, found);
    };
    let mut try_at = |at: &NamedTypeAt| -> Option<T> {
        let unit = index.unit_at(dwarf, at.in_types, at.unit)?;
        let e = unit.entry(at.die).ok()?;
        if !at_addr(&unit, &e) {
            return None;
        }
        found(&unit, &e)
    };
    for at in index.variables.get(want).into_iter().flatten() {
        if let Some(t) = try_at(at) {
            return Ok(Some(t));
        }
    }
    if addr.is_some() {
        // By address only: every variable, each DIE once (indexed by name and scoped name).
        let mut seen = HashSet::new();
        for at in index.variables.values().flatten() {
            if seen.insert((at.in_types, at.unit, at.die)) {
                if let Some(t) = try_at(at) {
                    return Ok(Some(t));
                }
            }
        }
    }
    Ok(None)
}

/// The type of the variable DIE `e`, from its declaration when it defines one.
fn variable_type<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
    depth: usize,
) -> Option<TypeGraph> {
    let declared = match e.attr_value(gimli::DW_AT_specification) {
        Some(v) => match resolve_ref(dwarf, unit, v) {
            Some((None, o)) => unit.entry(o).ok(),
            _ => None,
        },
        None => None,
    };
    let source = match &declared {
        Some(d) if e.attr_value(gimli::DW_AT_type).is_none() => d,
        _ => e,
    };
    let mut b = Builder::new(dwarf, depth);
    b.g.root = b.type_of(unit, source, 0)?;
    Some(b.g)
}

/// [`variable_at`] by walking every unit-level variable of `.debug_info`: one named
/// `name` at `addr`, else (with `addr`) any at `addr`.
fn variable_walked<'a, T>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    name: &str,
    addr: Option<u64>,
    at_addr: VarAtAddr<'_, 'a>,
    found: VarFound<'_, 'a, T>,
) -> Result<Option<T>> {
    let mut by_addr = None;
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
            let named = own.or_else(|| match e.attr_value(gimli::DW_AT_specification) {
                Some(v) => match resolve_ref(dwarf, &unit, v) {
                    Some((None, o)) => die_name(dwarf, &unit, &unit.entry(o).ok()?),
                    _ => None,
                },
                None => None,
            });
            if !at_addr(&unit, e) {
                continue;
            }
            if named.as_deref() == Some(name) {
                if let Some(t) = found(&unit, e) {
                    return Ok(Some(t));
                }
            } else if addr.is_some() && by_addr.is_none() {
                by_addr = found(&unit, e);
            }
        }
    }
    Ok(by_addr)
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

/// The variables in scope at `rel_pc` in `path` ([`super::find_frame_scope`]) and the
/// types of those `pick` chooses, one graph each with records expanded `depth` levels
/// deep, from one read of the DWARF (#445).
pub fn frame_variables_with_graphs(
    path: &str,
    rel_pc: u64,
    depth: usize,
    pick: impl FnOnce(&super::FrameScope) -> Vec<TypeDie>,
) -> Result<(super::FrameScope, HashMap<TypeDie, TypeGraph>)> {
    with_dwarf(path, |dwarf| {
        let Some(scope) = super::find_frame_scope(dwarf, rel_pc)? else {
            return Ok(None);
        };
        let dies = pick(&scope);
        Ok(Some((scope, graphs_in(dwarf, &dies, depth))))
    })?
    .ok_or_else(|| anyhow!("no DWARF function covers pc 0x{rel_pc:x} in {path} (built with -g?)"))
}

/// The types at `dies` ([`super::FrameVar::type_die`]), one graph each; a place with no
/// unit is left out.
fn graphs_in(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    dies: &[TypeDie],
    depth: usize,
) -> HashMap<TypeDie, TypeGraph> {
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
    out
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

    #[test]
    fn nested_arrays_are_named_outer_bound_first() {
        assert_eq!(array_name("int[3]", "2"), "int[2][3]");
        assert_eq!(array_name("int", "4"), "int[4]");
        assert_eq!(array_name("char *[3][5]", "2"), "char *[2][3][5]");
        assert_eq!(array_name("int[]", ""), "int[][]");
        let sp = parse_spelling("int[2][3]").unwrap();
        let mut g = TypeGraph {
            tys: vec![Ty::Base {
                name: "int".into(),
                size: 4,
                enc: Enc::Signed,
            }],
            root: 0,
            capped: false,
        };
        let mut root = 0;
        for d in sp.dims.iter().rev() {
            root = g.array_of(root, *d);
        }
        assert_eq!(g.name(root), "int[2][3]");
        assert_eq!(g.size(root), Some(24));
    }

    #[test]
    fn base_type_spellings_meet() {
        for (a, b) in [
            ("unsigned long", "long unsigned int"),
            ("unsigned long int", "long unsigned int"),
            ("unsigned", "unsigned int"),
            ("signed int", "int"),
            ("long long", "long long int"),
            ("short unsigned int", "unsigned short"),
            ("long double", "long double"),
        ] {
            assert_eq!(base_type_key(a), base_type_key(b), "{a} / {b}");
        }
        assert_ne!(base_type_key("signed char"), base_type_key("char"));
        assert_ne!(base_type_key("unsigned char"), base_type_key("char"));
        assert_ne!(base_type_key("long"), base_type_key("long long"));
        assert_eq!(base_type_key("my_t"), "my_t");
    }

    const INDEX_FIXTURE: &str = r#"
namespace a { struct Derived { int x; }; }
namespace b { struct Derived { long y; long z; }; }
namespace ns {
struct Base { int b0; };
struct Mid : Base { int m; };
struct Leaf : Mid { int l; };
int g_var = 7;
}
struct Plain { unsigned long u; int grid[2][3]; };
enum Color { RED, GREEN };
Plain g_plain;
a::Derived g_a;
b::Derived g_b;
ns::Leaf g_leaf;
Color g_color = GREEN;
int main() {
    static int local_static = 3;
    return g_plain.grid[0][0] + g_a.x + (int)g_b.y + g_leaf.l + ns::g_var + g_color + local_static;
}
"#;

    /// Builds `INDEX_FIXTURE` in a scratch dir named `tag` and stamps it an hour ahead of
    /// this host's clock (#913): the file never settles by its stamps.
    fn future_stamped_fixture(tag: &str) -> (std::path::PathBuf, std::time::SystemTime) {
        let dir = crate::review::test_support::scratch(tag);
        std::fs::write(dir.join("t.cpp"), INDEX_FIXTURE).unwrap();
        let status = std::process::Command::new("g++")
            .args(["-O0", "-g", "-o", "t", "t.cpp"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        let path = dir.join("t");
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        set_mtime(&path, future);
        // Let the ctime settle: only the future mtime keeps the file unsettled.
        std::thread::sleep(std::time::Duration::from_millis(100));
        (path, future)
    }

    fn set_mtime(path: &std::path::Path, at: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    /// #913: repeated lookups on a binary stamped in the future build its name index
    /// once: lookups while it is unsettled reuse the index of its bytes, and when its
    /// stamps have stayed the same for 2 s by Petard's clock it is settled and that index
    /// is the kept one.
    #[test]
    fn a_future_stamped_binary_builds_its_name_index_once() {
        // Other tests' lookups can push this file's index out of either cache while it
        // waits: then try again with a new file.
        for attempt in 0..5 {
            let tag = format!("913-future-{attempt}");
            if let Some(counts) = future_stamped_builds(&tag) {
                assert_eq!(counts, (1, 1), "builds when unsettled, then settled");
                return;
            }
        }
        panic!("the file's index kept being evicted");
    }

    /// One run of [`a_future_stamped_binary_builds_its_name_index_once`]: index builds
    /// after the unsettled lookups and after the settled ones; `None` when another test
    /// evicted the file's index meanwhile.
    fn future_stamped_builds(tag: &str) -> Option<(usize, usize)> {
        let (path, _) = future_stamped_fixture(tag);
        let path = path.to_string_lossy().into_owned();
        // `debug_info_status` says how far ahead it is.
        let (which, ahead) = super::super::stamp_ahead(&path).unwrap();
        assert_eq!(which, "mtime");
        assert!((3500..=3600).contains(&ahead.as_secs()), "{ahead:?}");
        let builds = || super::super::NAME_INDEX_BUILDS.with(|n| n.get());
        let b0 = builds();
        for _ in 0..3 {
            let g = graph_for_name(&path, "a::Derived", 1).unwrap();
            assert_eq!(g.size(g.root), Some(4));
        }
        let unsettled = builds() - b0;
        assert!(
            super::super::TYPE_NAME_INDEXES.of_path(&path).is_empty(),
            "not kept while unsettled"
        );
        std::thread::sleep(std::time::Duration::from_millis(2200));
        if !super::super::unsettled_index_held(&path) {
            return None;
        }
        for _ in 0..2 {
            let g = graph_for_name(&path, "::b::Derived", 1).unwrap();
            assert_eq!(g.size(g.root), Some(16));
        }
        let settled = builds() - b0;
        let kept = super::super::TYPE_NAME_INDEXES.of_path(&path).len();
        (kept == 1).then_some((unsettled, settled))
    }

    /// #915 review: an unsettled index whose build takes longer than its reuse window
    /// (the 245 MB case) is still the one kept once the future-stamped file settles:
    /// its age counts from the end of the build, and promotion takes it at any age.
    #[test]
    fn a_slow_unsettled_index_is_still_kept_when_the_file_settles() {
        // Other tests' lookups can push this file's index out while it waits: then try
        // again with a new file.
        for attempt in 0..3 {
            let tag = format!("913-slow-{attempt}");
            let (path, _) = future_stamped_fixture(&tag);
            let path = path.to_string_lossy().into_owned();
            *super::super::TEST_SLOW_UNSETTLED_INDEX.lock().unwrap() = Some((
                format!("petard-{tag}-"),
                super::super::UNSETTLED_INDEX_TTL + std::time::Duration::from_millis(500),
            ));
            let builds = || super::super::NAME_INDEX_BUILDS.with(|n| n.get());
            let b0 = builds();
            let t0 = std::time::Instant::now();
            let g = graph_for_name(&path, "a::Derived", 1).unwrap();
            assert_eq!(g.size(g.root), Some(4));
            *super::super::TEST_SLOW_UNSETTLED_INDEX.lock().unwrap() = None;
            if !super::super::unsettled_index_held(&path) {
                continue;
            }
            // Over 5 s later the stamps have stayed the same for 2 s: settled.
            let g = graph_for_name(&path, "::b::Derived", 1).unwrap();
            assert_eq!(g.size(g.root), Some(16));
            assert_eq!(builds() - b0, 1, "the slow build is the kept index");
            assert!(
                t0.elapsed() > super::super::UNSETTLED_INDEX_TTL,
                "the build was slow"
            );
            return;
        }
        panic!("the file's index kept being evicted");
    }

    /// #915 review: a future-stamped file first read while its ctime had not settled
    /// (but a clock tick after it) builds once: a later lookup finds only the future
    /// stamp unsettled and marks the same bytes' index for keeping.
    #[test]
    fn a_future_stamped_file_read_before_its_ctime_settled_builds_once() {
        let dir = crate::review::test_support::scratch("913-ctime");
        std::fs::write(dir.join("t.cpp"), INDEX_FIXTURE).unwrap();
        let status = std::process::Command::new("g++")
            .args(["-O0", "-g", "-o", "t", "t.cpp"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        let path = dir.join("t");
        set_mtime(
            &path,
            std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
        );
        // Past a clock tick, but not the 30 ms the ctime needs to settle.
        std::thread::sleep(std::time::Duration::from_millis(15));
        let path = path.to_string_lossy().into_owned();
        let builds = || super::super::NAME_INDEX_BUILDS.with(|n| n.get());
        let b0 = builds();
        graph_for_name(&path, "a::Derived", 1).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        graph_for_name(&path, "a::Derived", 1).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2200));
        // Another test's lookups pushed it out meanwhile: nothing to tell.
        if !super::super::unsettled_index_held(&path) {
            return;
        }
        let g = graph_for_name(&path, "::b::Derived", 1).unwrap();
        assert_eq!(g.size(g.root), Some(16));
        assert_eq!(builds() - b0, 1);
    }

    /// #913: the index of unsettled bytes is theirs alone: a rewrite that keeps the
    /// mtime but changes the size is read afresh.
    #[test]
    fn a_rewrite_with_the_same_mtime_and_another_size_builds_anew() {
        let (path, future) = future_stamped_fixture("913-rewrite");
        let shown = path.to_string_lossy().into_owned();
        let builds = || super::super::NAME_INDEX_BUILDS.with(|n| n.get());
        let b0 = builds();
        graph_for_name(&shown, "a::Derived", 1).unwrap();
        graph_for_name(&shown, "a::Derived", 1).unwrap();
        assert_eq!(builds() - b0, 1);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, &[0u8; 64]).unwrap();
        drop(f);
        set_mtime(&path, future);
        std::thread::sleep(std::time::Duration::from_millis(100));
        let g = graph_for_name(&shown, "a::Derived", 1).unwrap();
        assert_eq!(g.size(g.root), Some(4));
        assert_eq!(builds() - b0, 2, "another size: another index");
    }

    /// #445 review: a lookup by type or variable name reads the file's cached
    /// [`super::super::TypeNameIndex`] (built once per file identity, as `type_layout`'s
    /// lookups do) instead of walking every DIE on each call.
    #[test]
    fn lookups_reuse_the_cached_name_index() {
        use std::sync::atomic::Ordering;
        let dir = crate::review::test_support::scratch("dwarf-types-index");
        std::fs::write(dir.join("t.cpp"), INDEX_FIXTURE).unwrap();
        let status = std::process::Command::new("g++")
            .args(["-O0", "-g", "-o", "t", "t.cpp"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        let path = dir.join("t").to_string_lossy().into_owned();
        // Only bytes left alone for a moment have an identity to cache under (#629).
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let builds = || super::super::NAME_INDEX_BUILDS.with(|n| n.get());
        let walks = || FULL_WALKS.with(|n| n.get());
        let evictions = || {
            super::super::TYPE_NAME_INDEXES
                .evictions
                .load(Ordering::Relaxed)
        };
        let (b0, w0, e0) = (builds(), walks(), evictions());

        // Scoped names; a name two scopes answer to is refused, naming both.
        let g = graph_for_name(&path, "a::Derived", 1).unwrap();
        assert_eq!(g.size(g.root), Some(4));
        let g = graph_for_name(&path, "::b::Derived", 1).unwrap();
        assert_eq!(g.size(g.root), Some(16));
        let e = format!("{:#}", graph_for_name(&path, "Derived", 1).unwrap_err());
        assert!(
            e.contains("ambiguous: a::Derived, b::Derived") && e.contains("scoped name"),
            "{e}"
        );
        // gcc's base type spelling and a C programmer's.
        for spelled in ["unsigned long", "long unsigned int", "unsigned long int"] {
            let g = graph_for_name(&path, spelled, 1).unwrap();
            assert_eq!(
                (g.name(g.root), g.size(g.root)),
                ("long unsigned int", Some(8))
            );
        }
        let g = graph_for_name(&path, "Plain", 1).unwrap();
        let grid = g.member_type(g.root, "grid").unwrap();
        assert_eq!((g.name(grid), g.size(grid)), ("int[2][3]", Some(24)));
        let g = graph_for_name(&path, "enum Color", 1).unwrap();
        assert!(matches!(g.tys[g.root], Ty::Enum { .. }), "{g:?}");
        assert!(graph_for_name(&path, "struct Color", 1).is_err());
        // Base classes are expanded at the class's own level: depth 0 still shows them.
        let g = graph_for_name(&path, "ns::Leaf", 0).unwrap();
        let mid = g.member_type(g.root, "l").map(|_| ()).and_then(|_| {
            let Ty::Record { fields, .. } = &g.tys[g.root] else {
                return None;
            };
            fields.iter().find(|f| f.base).map(|f| f.ty)
        });
        let Some(Ty::Record {
            expanded: true,
            fields,
            ..
        }) = mid.map(|m| &g.tys[m])
        else {
            panic!("ns::Mid not expanded at depth 0: {g:?}");
        };
        assert!(fields.iter().any(|f| f.base), "{g:?}");
        // Variables by name and scoped name; a function's static is not a global.
        let g = graph_for_variable(&path, "ns::g_var", 1).unwrap().unwrap();
        assert_eq!(g.name(g.root), "int");
        assert!(graph_for_variable(&path, "g_var", 1).unwrap().is_some());
        let g = graph_for_variable(&path, "g_color", 1).unwrap().unwrap();
        assert!(matches!(g.tys[g.root], Ty::Enum { .. }), "{g:?}");
        assert!(graph_for_variable(&path, "local_static", 1)
            .unwrap()
            .is_none());
        // type_layout of an instance builds its graph in the same read, from the index.
        let ((resolved, _, members), graph) =
            super::super::type_layout_with_graph(&path, "Plain", 0, None, Some(1)).unwrap();
        assert_eq!(resolved, "Plain");
        assert!(!members.is_empty());
        let graph = graph.expect("type_layout's graph");
        assert_eq!(graph.size(graph.root), Some(32));

        // Every lookup above after the first used the index the first one built (an
        // eviction by a test running beside this one may cost one rebuild each).
        let rebuilt = builds() - b0;
        assert!(rebuilt >= 1, "the index was never built");
        assert!(
            rebuilt <= 1 + (evictions() - e0),
            "{rebuilt} index builds for one file"
        );
        assert_eq!(walks(), w0, "a lookup walked every DIE");

        // The walk (bytes of unknown identity) finds the same answers.
        with_dwarf(&path, |dwarf| {
            let sp = parse_spelling("Derived")?;
            let found = candidates_walked(dwarf, &sp, "Derived")?;
            let scopes: Vec<&str> = found.iter().map(|c| c.scoped.as_str()).collect();
            assert_eq!(scopes, ["a::Derived", "b::Derived"]);
            let sp = parse_spelling("unsigned long")?;
            assert_eq!(candidates_walked(dwarf, &sp, "unsigned long")?.len(), 1);
            let found = variable_walked(dwarf, "g_plain", None, &|_, _| true, &mut |u, e| {
                variable_type(dwarf, u, e, 1)
            })?;
            assert!(found.is_some());
            Ok(Some(()))
        })
        .unwrap();
    }
}
