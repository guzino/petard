// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Type layouts, typed value rendering and field writes by name.

use super::file_image::{self, FileImage};
use super::*;

impl DebugSession {
    /// `type_layout`: a struct's DWARF members; with `addr`, each member's address and
    /// (for scalars up to 8 bytes) its current value.
    ///
    /// `fields` keeps only matching members (#320), so one field of a large struct can be read
    /// without the rest: an exact name if one matches, else names containing it (#478).
    /// Members are one line each (`+0x8 b: long [8] @0x55d0… = 2`) unless `detail`.
    /// `depth` expands nested struct/union members (`hdr.len`) that many levels (#309); a
    /// pointer value that lands on a symbol is labelled with it (`= 0x55d0… <g_pair>`).
    pub fn type_layout(
        &mut self,
        name: &str,
        addr: Option<u64>,
        fields: &[String],
        detail: bool,
        depth: usize,
    ) -> Result<serde_json::Value> {
        // With an instance, virtual bases are placed from its vtable (#709), read only
        // from the main module's read-only mappings (#718) (and bases' typeinfo from other
        // modules', #741), whose files must be the ones these maps name (#741).
        let (maps, resolver) = self.regions_and_resolver()?;
        let path = resolver.main_module_path().map_err(|e| anyhow!(e))?;
        let tid = self.current_tid().ok();
        let source = Source::new(&resolver, &path, &maps, tid);
        let read = |obj: u64, slot: u64, size: u8| {
            vtable_facts(&source, tid?, addr?.wrapping_add(obj), slot, size)
        };
        let live = addr
            .and(tid)
            .map(|_| &read as &crate::symbols::VbaseReader<'_>);
        let (resolved, size, members) = crate::symbols::type_layout_live(&path, name, depth, live)?;
        let total = members.len();
        // With an instance, enums read by name and strings as text (#445).
        let graph = addr.and(tid).and_then(|_| {
            crate::symbols::dwarf_types::graph_for_name(&path, name, depth + 1)
                .or_else(|_| {
                    crate::symbols::dwarf_types::graph_for_name(&path, &resolved, depth + 1)
                })
                .ok()
        });
        let wanted = NameFilter::new(fields, members.iter().map(|m| m.name.as_str()), true);
        let members: Vec<Value> = members
            .into_iter()
            .filter(|m| wanted.keeps(&m.name))
            .map(|m| {
                let mut v = serde_json::json!({
                    "name": m.name,
                    "offset": m.offset,
                    "size": m.size,
                    "type": m.type_name,
                });
                if let Some(kind) = m.kind {
                    v["kind"] = serde_json::json!(kind.as_str());
                }
                if let Some(bits) = m.bit_size {
                    v["bit_size"] = serde_json::json!(bits);
                    v["bit_offset"] = serde_json::json!(m.bit_offset);
                }
                // A C++ base class subobject, named by its class (#698).
                if let Some(how) = m.base {
                    v["base"] = serde_json::json!(true);
                    if how == crate::symbols::BaseKind::Virtual {
                        v["virtual"] = serde_json::json!(true);
                        if m.offset.is_some() {
                            v["offset_from_vtable"] = serde_json::json!(true);
                        }
                    }
                }
                if let (Some(base), Some(offset)) = (addr, m.offset) {
                    let at = base.wrapping_add(offset);
                    v["addr"] = serde_json::json!(at);
                    v["addr_hex"] = serde_json::json!(format!("0x{at:x}"));
                    // Scalars only: an aggregate that happens to fit in 8 bytes has no value.
                    if let (Some(n @ 1..=8), Some(t), None, Some(_)) =
                        (m.size, tid, m.bit_size, m.kind)
                    {
                        let mut buf = vec![0u8; n as usize];
                        if read_proc_mem(t, at, &mut buf).is_ok() {
                            let mut word = [0u8; 8];
                            word[..buf.len()].copy_from_slice(&buf);
                            let raw = u64::from_le_bytes(word);
                            v["value"] = serde_json::json!(raw);
                            if m.kind == Some(ScalarKind::Pointer) && raw != 0 {
                                if let Some(sym) = resolver
                                    .locate(raw)
                                    .filter(|l| l.symbol.is_some())
                                    .map(|l| l.label())
                                {
                                    v["points_to"] = serde_json::json!(sym);
                                }
                            }
                        }
                    }
                    let text_ty = graph.as_ref().and_then(|g| {
                        let t = g.member_type(g.root, &m.name)?;
                        g.reads_as_text(t).then_some((g, t))
                    });
                    if let (Some((g, t)), Some(via), None) = (text_ty, tid, m.bit_size) {
                        let r = super::print_value::render_compact(via, &resolver, g, t, at);
                        v["value_text"] = serde_json::json!(r.text);
                    }
                }
                if detail {
                    // The decoded value, with the raw little-endian word beside it.
                    if let (Some(raw), Some(n), Some(kind)) = (v["value"].as_u64(), m.size, m.kind)
                    {
                        let shown = kind_value(raw, n, kind.as_str());
                        v["raw_hex"] = serde_json::json!(format!("0x{raw:x}"));
                        v["value"] = shown
                            .parse::<i64>()
                            .map(Value::from)
                            .or_else(|_| shown.parse::<u64>().map(Value::from))
                            // NaN/inf have no JSON number: keep them as text, as compact does.
                            .or_else(|_| {
                                shown
                                    .parse::<f64>()
                                    .ok()
                                    .filter(|f| f.is_finite())
                                    .map(Value::from)
                                    .ok_or(())
                            })
                            .unwrap_or(Value::from(shown));
                    }
                    v
                } else {
                    serde_json::json!(member_line(&v))
                }
            })
            .collect();
        let mut out = serde_json::json!({
            "type": resolved,
            "size": size,
            "module": path,
            "addr": addr,
            "member_count": total,
            "members": members,
        });
        // Why no virtual base was placed from the module's file, when it was not read.
        if let Some(why) = source.refusal() {
            out["virtual_bases_refused"] = serde_json::json!(why);
        }
        if !wanted.is_empty() {
            out["fields"] = wanted.echo();
            out["members_filtered_out"] = serde_json::json!(total - members.len());
        }
        Ok(out)
    }

    /// `write_memory` by field name (#309): the address and little-endian bytes that set
    /// member `field` (dotted for nested structs, `hdr.len`) of the `type_name` instance at
    /// `base` to `value`, plus a note for the result. Scalars only; a value that does not fit
    /// the field is refused rather than truncated.
    pub fn plan_field_write(
        &mut self,
        type_name: &str,
        base: u64,
        field: &str,
        value: &Value,
    ) -> Result<(u64, String, Value)> {
        let (maps, resolver) = self.regions_and_resolver()?;
        let path = resolver.main_module_path().map_err(|e| anyhow!(e))?;
        let depth = field.matches('.').count();
        // A field path nests one layout level per component (#741).
        if depth >= MAX_FIELD_DEPTH {
            bail!(
                "`{}…` has {} components, more than the {MAX_FIELD_DEPTH} a field path may \
                 have; nothing written: write it by address instead",
                field.chars().take(64).collect::<String>(),
                depth + 1
            );
        }
        // A virtual base is placed only from this live object's vtable (#709).
        let tid = self.current_tid().ok();
        let source = Source::new(&resolver, &path, &maps, tid);
        let read = |obj: u64, slot: u64, size: u8| {
            vtable_facts(&source, tid?, base.wrapping_add(obj), slot, size)
        };
        let (resolved, _, members) =
            crate::symbols::type_layout_live(&path, type_name, depth, Some(&read))?;
        let m = member_named(&members, field, &resolved)?;
        // A member of a virtual base, or the base itself: placed through the vtable. The
        // member's own name, since `field` may spell template arguments otherwise.
        let in_virtual = members.iter().any(|b| {
            b.base == Some(crate::symbols::BaseKind::Virtual)
                && (m.name == b.name || m.name.starts_with(&format!("{}.", b.name)))
        });
        if m.bit_size.is_some() {
            bail!("`{field}` is a bitfield; write its containing bytes with data instead");
        }
        let (Some(kind), Some(size @ 1..=8)) = (m.kind, m.size) else {
            bail!(
                "`{field}` is {} and not a scalar; write a scalar member, or bytes with data",
                m.type_name
            );
        };
        let bytes = encode_field_value(value, kind, size)
            .map_err(|e| anyhow!("value for `{field}` ({}, {size} bytes): {e}", m.type_name))?;
        let Some(offset) = m.offset else {
            if let (true, Some(why)) = (in_virtual, source.refusal()) {
                bail!(
                    "`{field}` is inside a virtual base of {resolved}, whose offset is read \
                     from the object's vtable in the module's file, and that file was not \
                     read: {why}; nothing written: write it by address instead"
                );
            }
            if in_virtual {
                bail!(
                    "`{field}` is inside a virtual base of {resolved}, whose offset is read \
                     from the object's vtable, and the object at 0x{base:x} does not give it \
                     soundly (its vptr is not the address point of a subobject of the class \
                     naming the base, in a vtable whose RTTI class has that subobject \
                     there, the base would not lie inside that object, or the memory is \
                     unreadable); nothing written: write it by address instead"
                );
            }
            bail!(
                "`{field}` has no known offset in {resolved}: DWARF places it with a \
                 location expression Petard does not evaluate"
            );
        };
        let at = base.wrapping_add(offset);
        let mut note = serde_json::json!({
            "type": resolved,
            "field": field,
            "field_type": m.type_name,
            "offset": offset,
            "size": size,
            "value": value,
        });
        if in_virtual {
            note["offset_from_vtable"] = serde_json::json!(true);
        }
        Ok((at, hex::encode(bytes), note))
    }
}

/// Where vtables and typeinfo may be read from (#718): the module whose DWARF gives the
/// layout (`path`), the other loaded modules for the typeinfo of a base class that one of
/// them defines (`std::runtime_error` in libstdc++, #741), and the target's mappings.
/// Their words are read from each module's ELF file on disk (`images`, loaded on first
/// use; the module is the one whose mapping holds the address), not from the process: a
/// program can rewrite its own vtable pages at runtime (`mprotect`), but not the binary.
/// A file is read only when it is the one mapped, and its parse is kept between calls
/// (#741, see [`file_image::load`]). `tid` reads the words a symbol relocation filled in,
/// to check them against the definition Petard finds (see [`Source::address`]).
struct Source<'a> {
    resolver: &'a Resolver,
    path: &'a str,
    maps: &'a [memory::MemRegion],
    tid: Option<Pid>,
    images: std::cell::RefCell<Vec<(String, Loaded)>>,
    /// The subobject lists read from each object's RTTI, by `(rtti, top, vtable symbol
    /// start)`: one read for all the virtual bases of one object (#741).
    lists: std::cell::RefCell<HashMap<(u64, u64, u64), Option<SubobjectList>>>,
}

/// A vtable's subobject list, shared by the virtual bases of one object (#741).
type SubobjectList = Arc<Vec<crate::symbols::Subobject>>;

/// A module's file image, or why it was not read.
type Loaded = std::result::Result<Arc<FileImage>, String>;

/// A pointer word of the ELF file as the dynamic loader fills it in.
#[derive(Debug, Clone)]
enum FilePtr {
    /// A runtime address in the module (a `RELATIVE` or `RELR` relocation, or the plain
    /// bytes of a module that is not relocated).
    Addr(u64),
    /// The mangled name of a symbol the word is relocated against, and the addend
    /// (`_ZTVN10__cxxabiv121__vmi_class_type_infoE` + 16).
    Sym(String, i64),
}

impl Source<'_> {
    fn new<'a>(
        resolver: &'a Resolver,
        path: &'a str,
        maps: &'a [memory::MemRegion],
        tid: Option<Pid>,
    ) -> Source<'a> {
        Source {
            resolver,
            path,
            maps,
            tid,
            images: Default::default(),
            lists: Default::default(),
        }
    }

    /// The file image of the module mapped at runtime `at`, and the link-time address and
    /// load bias of `at` in it.
    fn file_at(&self, at: u64) -> Option<(Arc<FileImage>, u64, u64)> {
        let (path, link, bias) = self.resolver.module_of(at)?;
        let mut images = self.images.borrow_mut();
        let image = match images.iter().find(|(p, _)| *p == path) {
            Some((_, image)) => image.clone(),
            None => {
                let image = file_image::load(&path, self.maps);
                images.push((path, image.clone()));
                image
            }
        };
        Some((image.ok()?, link, bias))
    }

    /// Why a module's file was not read, once a vtable or typeinfo word was asked of it
    /// (#741): the layout's own module first.
    fn refusal(&self) -> Option<String> {
        let images = self.images.borrow();
        let mut failed = images.iter().filter(|(_, image)| image.is_err());
        let first = failed
            .clone()
            .find(|(p, _)| p == self.path)
            .or_else(|| failed.next());
        first.and_then(|(_, image)| image.as_ref().err().cloned())
    }

    /// The constant `len`-byte word (offset-to-top, a vbase offset, typeinfo flags) at
    /// runtime `at`, from the file; `None` when a relocation writes any of those bytes
    /// (#744).
    fn constant(&self, at: u64, len: u64) -> Option<u64> {
        let (image, link, _) = self.file_at(at)?;
        matches!(image.reloc_over(link, len), Ok(None)).then_some(())?;
        image.bytes(link, len)
    }

    /// The pointer word at runtime `at`, from the file and its dynamic relocations.
    fn pointer(&self, at: u64, len: u64) -> Option<FilePtr> {
        let (image, link, bias) = self.file_at(at)?;
        match image.reloc_over(link, len).ok()? {
            Some(Some((None, addend))) => Some(FilePtr::Addr(bias.checked_add_signed(*addend)?)),
            Some(Some((Some(name), addend))) => Some(FilePtr::Sym(name.clone(), *addend)),
            Some(None) => None,
            // A module that is not relocated holds the address itself.
            None => (bias == 0).then(|| image.bytes(link, len).map(FilePtr::Addr))?,
        }
    }

    /// The runtime address the pointer word at `at` holds. A symbol relocation is followed
    /// to the definition the dynamic loader binds it to: the layout's own module's, which
    /// it finds first; else (a base class's typeinfo in libstdc++ or another library,
    /// #741) the one definition in all the loaded modules; either way only when the word
    /// the loader wrote at `at` holds that address. A name defined at several addresses (in
    /// two libraries, or a library loaded twice) is not guessed between.
    fn address(&self, at: u64, len: u64) -> Option<u64> {
        match self.pointer(at, len)? {
            FilePtr::Addr(a) => Some(a),
            FilePtr::Sym(name, addend) => {
                let defs = self.resolver.definitions(&name);
                let own: Vec<u64> = defs
                    .iter()
                    .filter(|(m, _)| m.as_str() == self.path)
                    .map(|&(_, a)| a)
                    .collect();
                let a = match (&own[..], &defs[..]) {
                    ([a], _) | ([], [(_, a)]) => *a,
                    _ => return None,
                };
                // The word the loader wrote must hold it, whichever module defines it.
                let n = usize::try_from(len).ok().filter(|n| *n <= 8)?;
                let mut buf = [0u8; 8];
                read_proc_mem(self.tid?, at, &mut buf[..n]).ok()?;
                (u64::from_le_bytes(buf) == a.checked_add_signed(addend)?).then_some(())?;
                let l = self.resolver.locate(a)?;
                (l.offset == 0 && l.mangled.as_deref() == Some(name.as_str())).then_some(())?;
                a.checked_add_signed(addend)
            }
        }
    }

    /// Whether the `len` bytes at `at` lie in one non-writable mapping.
    fn read_only(&self, at: u64, len: u64) -> bool {
        let Some(end) = at.checked_add(len) else {
            return false;
        };
        self.maps
            .iter()
            .any(|m| m.start <= at && end <= m.end && m.perms.as_bytes().get(1) == Some(&b'-'))
    }
}

/// What the vtable of the subobject at `obj` says about a virtual base whose offset it
/// holds `slot` bytes below its vptr (#709), as the Itanium C++ ABI lays a vtable out:
/// offset-to-top at `vptr[-2]`, the RTTI at `vptr[-1]`, virtual base offsets below.
/// `None` unless the vptr is a real address point: those two words and the slot lie,
/// word-aligned, in one vtable symbol (`_ZTV`, or a construction vtable `_ZTC` while a
/// base's constructor runs), offset-to-top is not positive, and the RTTI word points at
/// the start of a typeinfo symbol (`_ZTI`) naming the vtable's own class (for `_ZTC`,
/// the base being built). A null or stale vptr, memory not holding a dynamic object, or a
/// vptr into a vtable's function slots fails one of these. The RTTI class's base class
/// subobjects and their offsets are read from its `__si_class_type_info` /
/// `__vmi_class_type_info` lists (see [`rtti_subobjects`]), so that the caller can check
/// the vptr is the address point of the subobject it asks about (#718).
///
/// The vtable symbol and its typeinfo must be in `source.path`, the ELF whose DWARF gives
/// the layout (#718): a class of the same name in a shared library (built with hidden
/// visibility, so with its own vtable and typeinfo) can have another layout. A base
/// class's typeinfo may be in another loaded module (`std::runtime_error` in libstdc++,
/// #741), reached only through the relocations the dynamic loader binds (see
/// [`Source::address`]). Every vtable and typeinfo word read must lie in a non-writable
/// mapping: a vtable the program can write (`-z norelro`) could say anything. Only the
/// vptr comes from the process: every vtable and typeinfo word is read from its module's
/// file (see [`Source`]), which a program rewriting its vtable pages at runtime cannot
/// change.
fn vtable_facts(
    source: &Source<'_>,
    tid: Pid,
    obj: u64,
    slot: u64,
    size: u8,
) -> Option<crate::symbols::VtableFacts> {
    let n = usize::from(size);
    let w = u64::from(size);
    if (n != 4 && n != 8) || slot < 3 * w || !slot.is_multiple_of(w) {
        return None;
    }
    let word = |at: u64| {
        let mut buf = [0u8; 8];
        read_proc_mem(tid, at, &mut buf[..n]).ok()?;
        Some(u64::from_le_bytes(buf))
    };
    let signed = |raw: u64| match n {
        4 => i64::from(raw as u32 as i32),
        _ => raw as i64,
    };
    let (resolver, module) = (source.resolver, source.path);
    let vptr = word(obj)?;
    // The vtable symbol holding the address point's header, and its start.
    let header = vptr.checked_sub(2 * w)?;
    let table = resolver.locate(header)?;
    if table.module != module {
        return None;
    }
    let mangled = table.mangled.as_deref()?;
    let ctor = mangled.starts_with("_ZTC");
    if !(ctor || mangled.starts_with("_ZTV")) || !table.offset.is_multiple_of(w) {
        return None;
    }
    let start = header - table.offset;
    let at = vptr.checked_sub(slot)?;
    let slot_table = resolver.locate(at)?;
    if slot_table.module != module
        || slot_table.mangled.as_deref() != Some(mangled)
        || at - slot_table.offset != start
        || !source.read_only(header, 2 * w)
        || !source.read_only(at, w)
    {
        return None;
    }
    // Offset-to-top, the RTTI and the vbase offset come from the file, so a vtable the
    // program rewrote at runtime says what the compiler wrote.
    let offset_to_top = signed(source.constant(header, w)?);
    if offset_to_top > 0 {
        return None;
    }
    // The object the vtable describes (for `_ZTC`, the base being built), whose other
    // subobjects' vptrs point into this same vtable group.
    let top = obj.checked_add_signed(offset_to_top)?;
    let in_group = |at: u64| {
        source.read_only(at, w)
            && resolver.locate(at).is_some_and(|l| {
                l.module == module
                    && l.mangled.as_deref() == Some(mangled)
                    && at - l.offset == start
            })
    };
    // The vtable's own typeinfo is the module's; only those of bases may be elsewhere.
    let rtti = source.address(vptr - w, w)?;
    (resolver.module_of(rtti)?.0 == module).then_some(())?;
    // Read once per object and vtable for all its virtual bases (#741).
    let key = (rtti, top, start);
    let cached = source.lists.borrow().get(&key).cloned();
    let subobjects = match cached {
        Some(list) => list,
        None => {
            let list = rtti_subobjects(source, tid, rtti, w, top, &in_group).map(Arc::new);
            source.lists.borrow_mut().insert(key, list.clone());
            list
        }
    }?;
    let first = subobjects.first().map(|s| s.class.as_str());
    let demangled = table.symbol.as_deref()?;
    let construction = if ctor {
        // Built: the base whose constructor runs, which the RTTI names, `inside` bytes
        // into the complete object.
        let (built, complete, inside) = construction_vtable(mangled, demangled)?;
        if first != Some(crate::symbols::rtti_class_key(&built).as_str()) {
            return None;
        }
        Some((crate::symbols::rtti_class_key(&complete), inside))
    } else {
        let own = demangled.strip_prefix("vtable for ")?;
        (first == Some(crate::symbols::rtti_class_key(own).as_str())).then_some(())?;
        None
    };
    Some(crate::symbols::VtableFacts {
        vbase_offset: signed(source.constant(at, w)?),
        offset_to_top,
        subobjects,
        construction,
    })
}

/// The class the typeinfo object at `rtti` names (demangled, `n1::Diamond`) at offset 0,
/// then each base class subobject of it, breadth first, with its offset from `top`, the
/// address of the object the vtable describes (#718). `None` unless `rtti` is the start
/// of a typeinfo symbol (`_ZTI`). Bases are read from an `__si_class_type_info` (one base
/// pointer after the vptr and name, at the class's own offset) or
/// `__vmi_class_type_info` (flags, a count, then `{base, offset_flags}` pairs): a
/// non-virtual base sits `offset_flags >> 8` bytes into the class naming it; a virtual
/// one (flag 1) where the vbase offset `offset_flags >> 8` bytes from that class's live
/// vptr says, with the slot below the vptr's header in the vtable group (`in_group`).
/// Another kind, or a base that is not a typeinfo symbol, gives `None`; a base's typeinfo
/// may be in another loaded module (#741). A base repeated non-virtually is listed at
/// each of its offsets. Offset-to-top words, vbase offsets, RTTI words and typeinfo
/// contents are read from the ELF files of the modules holding them (see [`Source`]);
/// only the vptrs come from the process.
///
/// Every vptr relied on must be a genuine address point of its subobject in the group
/// (#718): the object's own at `top`, and that of each subobject whose class has a
/// virtual base. Its offset-to-top word is minus the subobject's offset (relative to the
/// base being built, for `_ZTC`) and its RTTI word is `rtti`. One that is not (a vptr
/// copied from another subobject, or bytes that are no vptr) gives `None`: a forged vptr
/// would otherwise only have to agree with itself. Each virtual base also records whether
/// a genuine address point of a subobject there is stored at its offset, which the
/// caller requires of a dynamic one.
fn rtti_subobjects(
    source: &Source<'_>,
    tid: Pid,
    rtti: u64,
    w: u64,
    top: u64,
    in_group: &dyn Fn(u64) -> bool,
) -> Option<Vec<crate::symbols::Subobject>> {
    let n = w as usize;
    let word = |at: u64| {
        let mut buf = [0u8; 8];
        read_proc_mem(tid, at, &mut buf[..n]).ok()?;
        Some(u64::from_le_bytes(buf))
    };
    let signed = |raw: u64| match n {
        4 => i64::from(raw as u32 as i32),
        _ => raw as i64,
    };
    let resolver = source.resolver;
    // A typeinfo symbol of any loaded module (#741): the base pointers that lead to one
    // in another module are the loader's bindings (see [`Source::address`]).
    let named = |ti: u64| {
        let l = resolver.locate(ti)?;
        let ok = l.offset == 0
            && source.read_only(ti, 2 * w)
            && resolver.module_of(ti).is_some()
            && l.mangled.as_deref().is_some_and(|m| m.starts_with("_ZTI"));
        ok.then_some(())?;
        let class = l.symbol?;
        // Matched against DWARF names, which spell template arguments their own way.
        Some(crate::symbols::rtti_class_key(
            class.strip_prefix("typeinfo for ")?,
        ))
    };
    // The vptr of the subobject `at` bytes into the object, when it is a genuine address
    // point of that subobject in the group.
    let address_point = |at: u64| {
        let vptr = word(top.checked_add(at)?)?;
        let header = vptr.checked_sub(2 * w)?;
        let ok = vptr.is_multiple_of(w)
            && in_group(header)
            && in_group(vptr - w)
            && signed(source.constant(header, w)?) == -i64::try_from(at).ok()?
            && source.address(vptr - w, w)? == rtti;
        ok.then_some(vptr)
    };
    // A virtual base of a class whose vptr is `vptr`: `off` bytes from it is the base's
    // offset from the class, in a slot below the vptr's header.
    let virtual_at = |vptr: u64, off: i64| {
        let slot = vptr.checked_add_signed(off)?;
        (off < -2 * w as i64 && in_group(slot)).then_some(())?;
        Some(signed(source.constant(slot, w)?))
    };
    address_point(0)?;
    let subobject = |class: String, at: u64, virtual_base: bool| crate::symbols::Subobject {
        class,
        at,
        virtual_base,
        address_point: virtual_base && address_point(at).is_some(),
    };
    let mut out = vec![subobject(named(rtti)?, 0, false)];
    let mut queue = std::collections::VecDeque::from([(rtti, 0u64)]);
    let mut seen = std::collections::HashSet::from([(rtti, 0u64)]);
    // Every typeinfo word comes from its module's file too. A typeinfo object of a kind
    // Petard does not read, a word it cannot take from the file, or a base it cannot name
    // (a typeinfo pointer whose binding is not one known definition) refuses the whole
    // list: a subobject left out would escape the caller's overlap checks.
    while let Some((ti, at)) = queue.pop_front() {
        let kind = match source.pointer(ti, w)? {
            FilePtr::Sym(name, _) => name,
            FilePtr::Addr(v) => resolver.locate(v)?.mangled?,
        };
        let base_at = |at: u64| source.read_only(at, w).then(|| source.address(at, w))?;
        let bases: Vec<(u64, u64, bool)> = if kind.contains("__si_class_type_info") {
            vec![(base_at(ti + 2 * w)?, at, false)]
        } else if kind.contains("__vmi_class_type_info") {
            source.read_only(ti + 2 * w, 8).then_some(())?;
            let count = source.constant(ti + 2 * w + 4, 4)?;
            (count <= MAX_DIRECT_BASES).then_some(())?;
            let mut entries = Vec::new();
            for i in 0..count {
                let entry = ti + 2 * w + 8 + i * 2 * w;
                source.read_only(entry, 2 * w).then_some(())?;
                entries.push((base_at(entry)?, signed(source.constant(entry + w, w)?)));
            }
            // A class with a virtual base is dynamic: its vptr must be genuine.
            let vptr = match entries.iter().any(|(_, flags)| flags & 1 != 0) {
                true => Some(address_point(at)?),
                false => None,
            };
            let mut bases = Vec::new();
            for (base, flags) in entries {
                let off = match (flags & 1, vptr) {
                    (0, _) => flags >> 8,
                    (_, Some(vptr)) => virtual_at(vptr, flags >> 8)?,
                    (_, None) => return None,
                };
                bases.push((base, at.checked_add_signed(off)?, flags & 1 != 0));
            }
            bases
        } else if kind.contains("__class_type_info") {
            Vec::new()
        } else {
            return None;
        };
        for (base, off, virtual_base) in bases {
            let b = (base, off);
            if !seen.insert(b) {
                continue;
            }
            (seen.len() <= MAX_SUBOBJECTS).then_some(())?;
            out.push(subobject(named(base)?, off, virtual_base));
            queue.push_back(b);
        }
    }
    Some(out)
}

/// Most components a `write_memory` field path may have (#741): each is one level of
/// layout nesting, which the extents walks of virtual bases nest inside.
const MAX_FIELD_DEPTH: usize = 512;

/// Most direct bases one `__vmi_class_type_info` may list (#741): far more than written
/// classes have, few enough that a crafted count costs little.
const MAX_DIRECT_BASES: u64 = 4096;

/// Most base class subobjects [`rtti_subobjects`] lists in one object (#741), all levels.
const MAX_SUBOBJECTS: usize = 16384;

/// `(built, complete, offset)` of a construction vtable `_ZTC<complete><offset>_<built>`
/// ("construction vtable for LC-in-DC"): the base whose constructor runs, the complete
/// class around it and the base's offset in it. The mangled name is split where the
/// two typeinfo names it implies demangle to the two class names the demangled one shows.
fn construction_vtable(mangled: &str, demangled: &str) -> Option<(String, String, u64)> {
    let body = mangled.strip_prefix("_ZTC")?;
    let names = demangled.strip_prefix("construction vtable for ")?;
    let class = |m: &str| {
        let ti = cpp_demangle::Symbol::new(format!("_ZTI{m}").as_bytes())
            .ok()?
            .demangle()
            .ok()?;
        Some(ti.strip_prefix("typeinfo for ")?.to_string())
    };
    let bytes = body.as_bytes();
    for i in 1..bytes.len() {
        if !bytes[i].is_ascii_digit() || bytes[i - 1].is_ascii_digit() {
            continue;
        }
        let end = i + bytes[i..].iter().take_while(|b| b.is_ascii_digit()).count();
        if bytes.get(end) != Some(&b'_') {
            continue;
        }
        let (Some(complete), Some(built)) = (class(&body[..i]), class(&body[end + 1..])) else {
            continue;
        };
        if names == format!("{built}-in-{complete}") {
            return Some((built, complete, body[i..end].parse().ok()?));
        }
    }
    None
}

/// Little-endian bytes of `value` for a scalar field of `size` bytes and `kind`. Integers
/// may be JSON numbers or strings (`-3`, `0x10`); pointers also take a symbol-free address.
fn encode_field_value(value: &Value, kind: ScalarKind, size: u64) -> Result<Vec<u8>> {
    let n = size as usize;
    if kind == ScalarKind::Float {
        let f = match value {
            Value::Number(x) => x.as_f64(),
            Value::String(t) => t.trim().parse::<f64>().ok(),
            _ => None,
        }
        .ok_or_else(|| anyhow!("expected a number, got {value}"))?;
        let fits = match n {
            4 => (f as f32).is_finite() || !f.is_finite(),
            _ => true,
        };
        if !fits {
            bail!("{f} does not fit a 4-byte float");
        }
        return match n {
            4 => Ok((f as f32).to_le_bytes().to_vec()),
            8 => Ok(f.to_le_bytes().to_vec()),
            _ => bail!("float of {n} bytes is not supported"),
        };
    }
    let int: i128 = match value {
        Value::Number(x) => x
            .as_i64()
            .map(i128::from)
            .or_else(|| x.as_u64().map(i128::from))
            .ok_or_else(|| anyhow!("expected an integer, got {value}"))?,
        Value::Bool(b) => i128::from(*b),
        Value::String(t) => {
            let t = t.trim();
            let (neg, digits) = match t.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, t),
            };
            let mag = match digits
                .strip_prefix("0x")
                .or_else(|| digits.strip_prefix("0X"))
            {
                Some(h) => u64::from_str_radix(h, 16),
                None => digits.parse::<u64>(),
            }
            .map_err(|_| anyhow!("expected an integer, got {t:?}"))?;
            if neg {
                -i128::from(mag)
            } else {
                i128::from(mag)
            }
        }
        _ => bail!("expected an integer, got {value}"),
    };
    let bits = 8 * n as u32;
    let (lo, hi) = match kind {
        ScalarKind::Signed => (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1),
        _ => (0, (1i128 << bits) - 1),
    };
    if int < lo || int > hi {
        bail!("{int} does not fit ({lo}..={hi})");
    }
    Ok((int as u64).to_le_bytes()[..n].to_vec())
}

/// The `frame_locals` `names` / `type_layout` `fields` filter (#478), one rule per entry:
/// an entry that equals some name exactly (case-sensitive) keeps only those exact names,
/// so `L` does not also pick `val` and `loop`. Any other entry keeps names containing it,
/// case ignored. With `paths` (`type_layout` member paths like `hdr.a`), the whole path or
/// its last component counts as exact, and an exact parent also keeps its `parent.*`
/// descendants, so `hdr` at depth 1 lists `hdr` and `hdr.a`, `hdr.b`, ...
pub(super) struct NameFilter {
    /// Each entry with whether it matched a name exactly, its lowercase form, and whether
    /// it matched only once template arguments are spelled alike (#718).
    pub(super) entries: Vec<(String, bool, String, bool)>,
    pub(super) paths: bool,
}

impl NameFilter {
    pub(super) fn new<'a>(
        wanted: &[String],
        names: impl Iterator<Item = &'a str> + Clone,
        paths: bool,
    ) -> Self {
        let entries = wanted
            .iter()
            .map(|w| {
                // As spelled first: `A<97>` keeps `A<97>`, not also `A<'a'>`.
                let raw = names.clone().any(|n| Self::same(n, w, paths, false));
                let spelled = !raw && names.clone().any(|n| Self::same(n, w, paths, true));
                (w.clone(), raw || spelled, w.to_lowercase(), spelled)
            })
            .collect();
        Self { entries, paths }
    }

    /// `name` is `entry`; for a member path, also when its last component is. With
    /// `spelled`, template arguments may be spelled either way (#718): `Box<long, 3>.x` is
    /// `Box<long int, 3>.x`.
    pub(super) fn same(name: &str, entry: &str, paths: bool, spelled: bool) -> bool {
        let same = |a: &str| match spelled {
            true => crate::symbols::same_type_spelling(a, entry),
            false => a == entry,
        };
        same(name) || (paths && name.rsplit('.').next().is_some_and(same))
    }

    /// `name` or, for a member path, one of its parent paths is exactly `entry`.
    pub(super) fn exact(&self, name: &str, entry: &str, spelled: bool) -> bool {
        if !self.paths {
            return name == entry;
        }
        let ends = name.match_indices('.').map(|(i, _)| i);
        ends.chain([name.len()])
            .any(|end| Self::same(&name[..end], entry, true, spelled))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn keeps(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        self.is_empty()
            || self.entries.iter().any(|(w, exact, lw, spelled)| {
                if *exact {
                    self.exact(name, w, *spelled)
                } else {
                    lower.contains(lw.as_str())
                }
            })
    }

    /// The entries echoed back with the rule each used: `{name, matched}`.
    pub(super) fn echo(&self) -> Value {
        self.entries
            .iter()
            .map(|(w, exact, _, _)| {
                serde_json::json!({
                    "name": w,
                    "matched": if *exact { "exact" } else { "substring" },
                })
            })
            .collect()
    }
}

/// The one member of `resolved` named `field`. Refused, listing each candidate's type and
/// offset, when several share the name: a write never guesses between them (#698).
fn member_named<'m>(
    members: &'m [crate::symbols::Member],
    field: &str,
    resolved: &str,
) -> Result<&'m crate::symbols::Member> {
    // As spelled first; else template arguments spelled either way (#718), still refused
    // when that names several members.
    let mut named: Vec<&crate::symbols::Member> =
        members.iter().filter(|m| m.name == field).collect();
    if named.is_empty() {
        named = members
            .iter()
            .filter(|m| crate::symbols::same_type_spelling(&m.name, field))
            .collect();
    }
    match named.as_slice() {
        [m] => Ok(m),
        [] => {
            let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
            bail!(
                "no member `{field}` in {resolved}; members: {}",
                names.join(", ")
            )
        }
        many => {
            let each: Vec<String> = many
                .iter()
                .map(|m| match m.offset {
                    Some(o) => format!("{} at +0x{o:x}", m.type_name),
                    None => format!("{} at an unknown offset", m.type_name),
                })
                .collect();
            bail!(
                "`{field}` names {} members of {resolved} ({}); nothing written: write the \
                 bytes at the intended offset with addr and data instead",
                many.len(),
                each.join(", ")
            )
        }
    }
}

/// One `type_layout` member as a line: `+0x8 b: long [8] @0x55d0… = 2`, with
/// `bits a..b of the struct (bytes c..d, type size n)` for bitfields in place of `[n]`
/// (`N bits at an unknown position (type size n)` when the bits cannot be placed);
/// address and value appear only when an instance was given. An unknown offset is `+?`.
/// A C++ base class reads `+0x0 Base: base struct Base [24]` (`virtual base` for a
/// virtual one, at `+?` unless read from an instance's vtable).
fn member_line(m: &Value) -> String {
    let mut s = match m["offset"].as_u64() {
        Some(offset) => format!("+0x{offset:x}"),
        None => "+?".to_string(),
    };
    let base = match (m["base"].as_bool(), m["virtual"].as_bool()) {
        (Some(true), Some(true)) => "virtual base ",
        (Some(true), _) => "base ",
        _ => "",
    };
    s.push_str(&format!(
        " {}: {base}{}",
        m["name"].as_str().unwrap_or("?"),
        m["type"].as_str().unwrap_or("?"),
    ));
    let size = m["size"].as_u64();
    if let Some(bits) = m["bit_size"].as_u64() {
        // The bits and the bytes they span; `size` is the declared type's, not a span.
        let mut about = Vec::new();
        match m["bit_offset"].as_u64() {
            Some(from) => {
                let to = from + bits;
                s.push_str(&format!(" bits {from}..{to} of the struct"));
                about.push(format!("bytes {}..{}", from / 8, to.div_ceil(8)));
            }
            None => s.push_str(&format!(" {bits} bits at an unknown position")),
        }
        if let Some(n) = size {
            about.push(format!("type size {n}"));
        }
        if !about.is_empty() {
            s.push_str(&format!(" ({})", about.join(", ")));
        }
    } else if let Some(n) = size {
        s.push_str(&format!(" [{n}]"));
    }
    if let Some(at) = m["addr_hex"].as_str() {
        s.push_str(&format!(" @{at}"));
    }
    if let Some(text) = m["value_text"].as_str() {
        s.push_str(&format!(" = {text}"));
    } else if let (Some(v), Some(n)) = (m["value"].as_u64(), m["size"].as_u64()) {
        s.push_str(&format!(
            " = {}",
            match m["kind"].as_str() {
                Some(kind) => kind_value(v, n, kind),
                None => typed_value(v, n, m["type"].as_str().unwrap_or("")),
            }
        ));
        if let Some(sym) = m["points_to"].as_str() {
            s.push_str(&format!(" <{sym}>"));
        }
    }
    s
}

/// A little-endian scalar of `size` bytes shown by its DWARF encoding (`signed`,
/// `unsigned`, `float`, `pointer`), which already follows typedefs and qualifiers.
pub(super) fn kind_value(raw: u64, size: u64, kind: &str) -> String {
    match (kind, size) {
        ("float", 4) => format!("{}", f32::from_bits(raw as u32)),
        ("float", 8) => format!("{}", f64::from_bits(raw)),
        ("pointer", _) => format!("0x{raw:x}"),
        ("signed", 1..=8) => {
            let shift = 64 - 8 * size as u32;
            format!("{}", ((raw << shift) as i64) >> shift)
        }
        _ => format!("{raw}"),
    }
}

/// Fallback when DWARF gave no encoding. A little-endian scalar of `size` bytes shown by its C type: floats as floats, signed
/// integers sign-extended, pointers in hex, everything else unsigned.
fn typed_value(raw: u64, size: u64, ty: &str) -> String {
    let t = ty.trim();
    if t.ends_with('*') {
        return format!("0x{raw:x}");
    }
    match (t, size) {
        ("float", 4) => return format!("{}", f32::from_bits(raw as u32)),
        ("double", 8) => return format!("{}", f64::from_bits(raw)),
        _ => {}
    }
    let unsigned = t.contains("unsigned")
        || t.starts_with("uint")
        || t.starts_with("u_")
        || matches!(
            t,
            "size_t" | "uintptr_t" | "bool" | "_Bool" | "u8" | "u16" | "u32" | "u64"
        );
    let signed = !unsigned
        && (t.starts_with("int")
            || t.starts_with("signed")
            || matches!(
                t,
                "char"
                    | "short"
                    | "long"
                    | "long long"
                    | "long int"
                    | "short int"
                    | "ssize_t"
                    | "intptr_t"
                    | "ptrdiff_t"
                    | "off_t"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
            ));
    if signed && (1..=8).contains(&size) {
        let shift = 64 - 8 * size as u32;
        return format!("{}", ((raw << shift) as i64) >> shift);
    }
    format!("{raw}")
}

#[cfg(test)]
mod typed_value_tests {
    use super::{kind_value, member_line, member_named, typed_value, ScalarKind, Value};

    #[test]
    fn scalars_show_by_their_c_type() {
        assert_eq!(typed_value(0xffff_fffb, 4, "int"), "-5");
        assert_eq!(typed_value(0xfb, 1, "char"), "-5");
        assert_eq!(typed_value(0xffff_fffb, 4, "unsigned int"), "4294967291");
        assert_eq!(typed_value(0xffff_fffb, 4, "uint32_t"), "4294967291");
        assert_eq!(typed_value(u64::MAX, 8, "int64_t"), "-1");
        assert_eq!(typed_value(1.5f64.to_bits(), 8, "double"), "1.5");
        assert_eq!(
            typed_value(u64::from(2.25f32.to_bits()), 4, "float"),
            "2.25"
        );
        assert_eq!(typed_value(0x5555_0000, 8, "struct node *"), "0x55550000");
        assert_eq!(typed_value(7, 4, "enum color"), "7");
        assert_eq!(kind_value(0xffff_fff5, 4, "signed"), "-11");
        assert_eq!(kind_value(u64::MAX - 5, 8, "signed"), "-6");
        assert_eq!(kind_value(0xffff_fff5, 4, "unsigned"), "4294967285");
        assert_eq!(kind_value(1.5f64.to_bits(), 8, "float"), "1.5");
        assert_eq!(kind_value(0x10, 8, "pointer"), "0x10");
        // A bitfield line shows its bits and the bytes they span; `size` is the type's.
        let bf = |offset: Value, bit_offset: Value| {
            member_line(&serde_json::json!({
                "name": "y", "type": "unsigned int", "offset": offset, "size": 4,
                "bit_size": 20, "bit_offset": bit_offset,
            }))
        };
        assert_eq!(
            bf(3.into(), 28.into()),
            "+0x3 y: unsigned int bits 28..48 of the struct (bytes 3..6, type size 4)"
        );
        assert_eq!(
            bf(Value::Null, Value::Null),
            "+? y: unsigned int 20 bits at an unknown position (type size 4)"
        );
        assert_eq!(
            member_line(&serde_json::json!({
                "name": "a", "type": "long", "offset": 8, "size": 8,
            })),
            "+0x8 a: long [8]"
        );
        // A base class subobject is named by its class; a virtual one has no offset.
        assert_eq!(
            member_line(&serde_json::json!({
                "name": "Base", "type": "struct Base", "offset": 0, "size": 24, "base": true,
            })),
            "+0x0 Base: base struct Base [24]"
        );
        assert_eq!(
            member_line(&serde_json::json!({
                "name": "V", "type": "V", "offset": null, "size": 4, "base": true,
                "virtual": true,
            })),
            "+? V: virtual base V [4]"
        );
    }

    /// A field name that several members share is refused with every candidate's type
    /// and offset, never resolved to the first (#698).
    #[test]
    fn same_named_members_are_refused_with_their_offsets() {
        let member = |name: &str, offset: Option<u64>, ty: &str| crate::symbols::Member {
            name: name.to_string(),
            offset,
            size: Some(4),
            type_name: ty.to_string(),
            bit_size: None,
            bit_offset: None,
            kind: Some(ScalarKind::Signed),
            base: None,
            dsize: None,
        };
        let members = [
            member("x", Some(0), "int"),
            member("x", Some(4), "unsigned int"),
            member("x", None, "long"),
            member("y", Some(8), "int"),
        ];
        let e = member_named(&members, "x", "S").unwrap_err().to_string();
        assert_eq!(
            e,
            "`x` names 3 members of S (int at +0x0, unsigned int at +0x4, long at an unknown \
             offset); nothing written: write the bytes at the intended offset with addr and \
             data instead"
        );
        assert_eq!(member_named(&members, "y", "S").unwrap().offset, Some(8));
        let e = member_named(&members, "z", "S").unwrap_err().to_string();
        assert_eq!(e, "no member `z` in S; members: x, x, x, y");
    }
}
