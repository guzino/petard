// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Symbols, DWARF line tables and `.eh_frame` unwind rules for live targets.
//!
//! Every ELF file mapped into the target (the program, its shared libraries) is parsed
//! once and cached by path, size and mtime. A [`Resolver`] pairs those files with the
//! load bias read from `/proc/<pid>/maps`, so callers can turn `symbol`, `symbol+0x10`,
//! `file.c:123` or a hex/decimal string into a runtime address, and turn a runtime
//! address back into `symbol+0xoff (file.c:123)`. The same files give the call-frame
//! rules used by the `backtrace` tool.
//!
//! Code outside every mapped file (JIT output) is named from the target's perf map,
//! `/tmp/perf-<pid>.map`, when the runtime writes one.

use crate::memory::MemRegion;
use anyhow::{anyhow, bail, Context, Result};
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol, SymbolKind};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const PAGE: u64 = 0x1000;
/// Files bigger than this are not parsed (symbols only matter for code we can load).
const MAX_ELF_BYTES: u64 = 512 * 1024 * 1024;
/// Module name of locations named by the perf map; `perf-map!name` resolves there only.
pub const PERF_MAP_MODULE: &str = "[perf-map]";
/// The perf map is written by the target, so everything taken from it is bounded.
const MAX_PERF_MAP_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PERF_MAP_READ: u64 = 8 * 1024 * 1024;
const MAX_PERF_MAP_ENTRIES: usize = 1 << 20;
const MAX_PERF_NAME_CHARS: usize = 256;

/// One function or data symbol, at its link-time (unbiased) address.
#[derive(Debug, Clone)]
struct Sym {
    addr: u64,
    size: u64,
    /// Demangled name: `ns::Widget::poke(int)`, `core::ptr::drop_in_place<T>`, `main`.
    name: String,
    /// The raw ELF name when demangling changed it.
    mangled: Option<String>,
    /// A C++ name without parameters or cv/ref qualifiers (`ns::Widget::poke`), when that
    /// differs from `name`. Clones (`.cold`, `.isra.0`) have none.
    short: Option<String>,
    /// `name` came from the Itanium C++ demangler.
    cpp: bool,
    func: bool,
    /// `STB_LOCAL`: file-local (`static`), so other translation units may reuse the name.
    local: bool,
    /// Defined in `.dynsym` with default visibility: other modules can bind to it.
    exported: bool,
}

impl Sym {
    /// Demangles `raw`. Rust legacy names (`_ZN...17h<hash>E`) also start with `_Z`, so
    /// they go to the Rust demangler, which leaves the hash out.
    fn new(raw: &str, addr: u64, size: u64, func: bool) -> Self {
        let mut sym = Sym {
            addr,
            size,
            name: raw.to_string(),
            mangled: None,
            short: None,
            cpp: false,
            func,
            local: false,
            exported: false,
        };
        let parsed = (raw.starts_with("_Z") && !is_rust_legacy(raw))
            .then(|| cpp_demangle::Symbol::new(raw.as_bytes()).ok())
            .flatten();
        if let Some((parsed, Ok(name))) = parsed.map(|p| {
            let name = p.demangle();
            (p, name)
        }) {
            // Mangled names hold no `.` except a clone suffix.
            if func && !raw.contains('.') {
                let options = cpp_demangle::DemangleOptions::new()
                    .no_params()
                    .no_return_type();
                sym.short = parsed
                    .demangle_with_options(&options)
                    .ok()
                    .map(|s| strip_abi_tags(strip_qualifiers(&s)))
                    .filter(|s| *s != name);
            } else if !func {
                // `g_str[abi:cxx11]` (a global of a type with an ABI tag, #852) is found
                // as `g_str`, the name the source and the DWARF give it.
                sym.short = Some(strip_abi_tags(&name)).filter(|s| *s != name);
            }
            sym.name = name;
            sym.mangled = Some(raw.to_string());
            sym.cpp = true;
            return sym;
        }
        let name = format!("{:#}", rustc_demangle::demangle(raw));
        if name != raw {
            sym.name = name;
            sym.mangled = Some(raw.to_string());
        }
        sym
    }

    /// The name as it is in the ELF file.
    fn raw(&self) -> &str {
        self.mangled.as_deref().unwrap_or(&self.name)
    }
}

/// `ns::name[abi:cxx11]` -> `ns::name`: GCC's ABI tags, which the source never spells.
fn strip_abi_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find("[abi:") {
        out.push_str(&rest[..at]);
        match rest[at..].find(']') {
            Some(end) => rest = &rest[at + end + 1..],
            None => {
                rest = &rest[at..];
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `ns::Widget::operator() const` -> `ns::Widget::operator()`.
fn strip_qualifiers(mut s: &str) -> &str {
    while let Some(rest) = [" const", " volatile", " &&", " &"]
        .iter()
        .find_map(|q| s.strip_suffix(q))
    {
        s = rest;
    }
    s
}

/// Ends in rustc's legacy hash segment: `17h` + 16 hex digits + `E`.
fn is_rust_legacy(raw: &str) -> bool {
    raw.strip_suffix('E')
        .and_then(|s| s.get(s.len().checked_sub(19)?..))
        .and_then(|tail| tail.strip_prefix("17h"))
        .is_some_and(|hash| hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// One DWARF line-table row: link-time address, interned file, line.
#[derive(Debug, Clone, Copy)]
struct LineRow {
    addr: u64,
    file: u32,
    line: u32,
    is_stmt: bool,
    end_sequence: bool,
    /// Address of the end_sequence row closing this row's sequence: the row covers no pc
    /// at or past it.
    sequence_end: u64,
}

/// Parsed, position-independent view of one ELF file.
pub struct ElfInfo {
    path: String,
    /// (file offset, vaddr) of each PT_LOAD segment, page-aligned down.
    segments: Vec<(u64, u64)>,
    /// Highest link-time `vaddr + memsz` over the PT_LOAD segments, so the anonymous
    /// tail past the file-backed bytes (`.bss`, Go's `.noptrbss`) still counts as ours.
    image_end: u64,
    syms: Vec<Sym>,
    /// File-local data of the debug file's `.symtab` (glibc's `main_arena`), apart from
    /// `syms` so it never makes a bare name ambiguous: only `Resolver::debug_local_data`
    /// reads it (#846).
    debug_data: Vec<Sym>,
    /// Demangled and mangled names.
    by_name: HashMap<String, Vec<usize>>,
    /// C++ names without parameters; overloads share a key.
    by_short: HashMap<String, Vec<usize>>,
    /// Data relocations of the dynamic linker (`R_X86_64_GLOB_DAT`, `R_X86_64_64`,
    /// `R_X86_64_COPY`) by the raw name of their symbol: `(link-time r_offset, addend)`.
    /// The slot at `r_offset` (plus the load bias) holds the address the dynamic linker
    /// bound the name to for this module, which `Resolver::eval_symbol` reads.
    data_relocs: HashMap<String, Vec<(u64, i64)>>,
    /// `R_X86_64_COPY` relocations by the raw name of their symbol: the link-time
    /// addresses of the copies this module (a program) holds of a library's variables.
    copy_relocs: HashMap<String, Vec<u64>>,
    /// Each compilation unit's source path (`DW_AT_name`, joined to `DW_AT_comp_dir` when
    /// relative), read at the first `file:` qualifier no line table knows (#881).
    unit_paths: std::sync::OnceLock<Vec<String>>,
    /// `DT_SYMBOLIC` or `DF_SYMBOLIC`: the module looks names up in itself first.
    symbolic: bool,
    /// Thread-local (`STT_TLS`) symbols, raw and demangled names: their value is an
    /// offset in each thread's TLS block, not an address, so they are kept apart.
    tls: HashSet<String>,
    /// Loaded sections as `(link-time start, size, name)`, sorted by start.
    sections: Vec<(u64, u64, String)>,
    /// Read at parse time from the file's own DWARF; from a separate debug file at first use,
    /// through [`DEBUG_LINE_TABLES`].
    line_table: std::sync::OnceLock<Arc<LineTable>>,
    /// The separate debug file's bytes and identity until its line table is read.
    pending_lines: Mutex<Option<(Vec<u8>, Option<DwarfFileId>)>>,
    /// A worker thread was started to read that line table (#892).
    lines_warming: AtomicBool,
    build_id: Option<Vec<u8>>,
    /// Where the DWARF behind `lines`, the static symbols and the types comes from (#433).
    debug_source: DebugSource,
    /// The separate debug file read, for a `build-id` or `debuglink` source.
    debug_file: Option<String>,
    /// The search for a separate debug file; `None` when the DWARF is inline.
    debug_lookup: Option<Arc<DebugLookup>>,
    /// Whether there is a `.debug_info` to read types and variables from.
    has_types: bool,
    little_endian: bool,
    /// An ELF32 file (`-m32`): its `.eh_frame` numbers registers the i386 way and its
    /// stack words are 4 bytes (#899).
    elf32: bool,
    eh_frame: Option<(Vec<u8>, u64)>,
    text_addr: u64,
}

/// [`Resolver::copy_relocation_at`]: a program's copy of a library's variable.
#[derive(Debug, Clone)]
pub struct CopySource {
    /// The symbol's raw name.
    pub name: String,
    /// The program copy's `st_size`.
    pub copy_size: u64,
    /// The defining library's path, its variable's module-relative address and `st_size`.
    pub lib: String,
    pub lib_rel: u64,
    pub lib_size: u64,
}

/// Why a module has no line table.
#[derive(Debug, Clone)]
struct DwarfProblem {
    /// No DWARF at all (stripped, built without -g), as opposed to DWARF Petard cannot read.
    missing: bool,
    text: String,
}

/// Line tables of separate debug files by the debug file's identity, shared by every
/// session: glibc's has about 290k rows, read once rather than at each launch (#433).
static DEBUG_LINE_TABLES: FileCache<LineTable> = FileCache::with_capacity(8);

/// One module's DWARF line table.
#[derive(Default)]
struct LineTable {
    files: Vec<String>,
    lines: Vec<LineRow>,
    /// Why `lines` is empty: no `.debug_line`, or DWARF that failed to decompress or parse.
    dwarf_error: Option<DwarfProblem>,
}

impl LineTable {
    /// The line table of `file` (module `path`; `debug_path` when `file` is its separate
    /// debug file). `missing` says why there is none when `file` has no `.debug_line`.
    fn read(
        path: &str,
        file: &object::File<'_>,
        debug_path: Option<&str>,
        missing: String,
    ) -> Self {
        if file.section_by_name(".debug_line").is_none() {
            let missing = DwarfProblem {
                missing: true,
                text: missing,
            };
            return Self {
                dwarf_error: Some(missing),
                ..Self::default()
            };
        }
        match read_line_table(file, file.is_little_endian()) {
            Ok((files, lines)) => Self {
                files,
                lines,
                dwarf_error: None,
            },
            Err(e) => {
                tracing::debug!("{path}: no DWARF line table: {e:#}");
                let text = match debug_path {
                    Some(d) => format!("debug file {d}: {e:#}"),
                    None => format!("{e:#}"),
                };
                let unreadable = DwarfProblem {
                    missing: false,
                    text,
                };
                Self {
                    dwarf_error: Some(unreadable),
                    ..Self::default()
                }
            }
        }
    }
}

impl ElfInfo {
    /// The line table, read from the separate debug file on first use.
    fn line_table(&self) -> &LineTable {
        self.line_table.get_or_init(|| {
            let (data, id) = lock(&self.pending_lines).take().unwrap_or_default();
            let debug_path = self.debug_file.as_deref().unwrap_or_default();
            let build = || {
                #[cfg(test)]
                drop(lock(&LINE_TABLE_HOLD));
                self.read_debug_lines(&data, debug_path)
            };
            match id {
                Some(id) => DEBUG_LINE_TABLES.get_or_build(&id, build),
                None => Arc::new(build()),
            }
        })
    }

    /// The line table when it is at hand without reading a separate debug file now
    /// (#892): read already, the file's own (read at parse), or kept for this debug file
    /// by [`DEBUG_LINE_TABLES`]. Otherwise `None`, and a worker thread reads it, so a stop
    /// report does not wait for it: glibc's takes about 225 ms to inflate and parse.
    fn line_table_now(self: &Arc<Self>) -> Option<&LineTable> {
        if let Some(table) = self.line_table.get() {
            return Some(table);
        }
        let kept = lock(&self.pending_lines)
            .as_ref()
            .and_then(|(_, id)| id.as_ref())
            .is_some_and(|id| DEBUG_LINE_TABLES.contains(id));
        if kept {
            return Some(self.line_table());
        }
        if !self.lines_warming.swap(true, Ordering::Relaxed) {
            let info = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("petard-lines".into())
                .spawn(move || {
                    info.line_table();
                });
            if spawned.is_err() {
                self.lines_warming.store(false, Ordering::Relaxed);
            }
        }
        None
    }

    /// The line table of the separate debug file whose bytes are `data`.
    fn read_debug_lines(&self, data: &[u8], debug_path: &str) -> LineTable {
        match object::File::parse(data) {
            Ok(file) => {
                let missing = format!("its debug file {debug_path} has no .debug_line section");
                LineTable::read(&self.path, &file, Some(debug_path), missing)
            }
            Err(e) => LineTable {
                dwarf_error: Some(DwarfProblem {
                    missing: false,
                    text: format!("debug file {debug_path}: parse ELF: {e}"),
                }),
                ..LineTable::default()
            },
        }
    }

    #[cfg(test)]
    fn parse(path: &str, data: &[u8]) -> Result<Self> {
        Self::parse_with_meta(path, data, None)
    }

    /// Parses `data`, the bytes of `path` (whose metadata is `meta`, when known to describe
    /// them). Without `.debug_info` of its own, lines and static symbols come from its
    /// separate debug file when one is found (#433).
    fn parse_with_meta(path: &str, data: &[u8], meta: Option<&fs::Metadata>) -> Result<Self> {
        let file = object::File::parse(data).context("parse ELF")?;
        if file.format() != object::BinaryFormat::Elf {
            bail!("{path} is not an ELF file");
        }
        let inline = file.section_by_name(".debug_info").is_some();
        let (debug_lookup, debug) = if inline {
            (None, None)
        } else {
            let (lookup, found) = debug_file::separate_debug_file(path, meta, &file);
            (Some(lookup), found)
        };
        let mut debug = debug;
        let debug_elf = match &debug {
            Some(d) => Some(object::File::parse(&*d.data).context("parse debug file")?),
            None => None,
        };
        let segments = file
            .segments()
            .map(|s| (s.file_range().0 & !(PAGE - 1), s.address() & !(PAGE - 1)))
            .collect();
        let image_end = file
            .segments()
            .map(|s| s.address().saturating_add(s.size()))
            .max()
            .unwrap_or(0);
        let mut syms = Vec::new();
        let mut tls = HashSet::new();
        let dynamic = file.dynamic_symbols().map(|s| (true, s));
        add_symbols(
            file.symbols().map(|s| (false, s)).chain(dynamic),
            &mut syms,
            &mut tls,
        );
        // A stripped library keeps only `.dynsym`; its debug file's `.symtab` names the
        // static functions (`_int_free`). Only functions: its file-local data (ld.so's own
        // `environ`) would make names the program and libc define ambiguous.
        let mut debug_data = Vec::new();
        if let Some(debug) = &debug_elf {
            let functions = debug.symbols().filter(|s| s.kind() == SymbolKind::Text);
            add_symbols(functions.map(|s| (false, s)), &mut syms, &mut tls);
            let local_data = debug
                .symbols()
                .filter(|s| s.kind() == SymbolKind::Data && s.is_local());
            add_symbols(
                local_data.map(|s| (false, s)),
                &mut debug_data,
                &mut HashSet::new(),
            );
        }
        syms.extend(plt_stubs(&file));
        // The raw name last, so the `.symtab` and `.dynsym` entries of one symbol are
        // adjacent even when an alias shares its address and size.
        syms.sort_by(|a, b| {
            a.addr
                .cmp(&b.addr)
                .then(b.size.cmp(&a.size))
                .then_with(|| a.raw().cmp(b.raw()))
        });
        // By raw name: GCC's C1/C2 constructor and D1/D2 destructor aliases share one
        // address and one demangled name, and each mangled name must still resolve.
        syms.dedup_by(|a, b| {
            let same = a.addr == b.addr && a.raw() == b.raw();
            if same {
                // The `.symtab` and `.dynsym` entries of one symbol: keep what each knows.
                b.exported |= a.exported;
            }
            same
        });
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_short: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, s) in syms.iter().enumerate() {
            for key in std::iter::once(&s.name).chain(&s.mangled) {
                by_name.entry(key.clone()).or_default().push(i);
            }
            if let Some(short) = &s.short {
                by_short.entry(short.clone()).or_default().push(i);
            }
        }
        let mut sections: Vec<(u64, u64, String)> = file
            .sections()
            .filter(|s| s.address() != 0 && s.size() > 0)
            .filter_map(|s| Some((s.address(), s.size(), s.name().ok()?.to_string())))
            // `.tbss` occupies no address space; it would shadow the section after it.
            .filter(|(_, _, name)| name != ".tbss")
            .collect();
        sections.sort();
        let little_endian = file.is_little_endian();
        let elf32 = !file.is_64();
        // A separate debug file's line table is read at its first use, not here: glibc's
        // is large, and a stop that never shows a libc frame should not pay for it.
        let debug_id = debug.as_ref().zip(debug_elf.as_ref()).and_then(|(d, elf)| {
            d.unchanged
                .then(|| DwarfFileId::new(&d.path, &d.meta, elf.build_id().ok().flatten()))
        });
        drop(debug_elf);
        let line_table = std::sync::OnceLock::new();
        let pending_lines = Mutex::new(
            debug
                .as_mut()
                .map(|d| (std::mem::take(&mut d.data), debug_id)),
        );
        if debug.is_none() {
            let missing = match &debug_lookup {
                Some(lookup) => lookup.missing_reason(".debug_line"),
                None => "no .debug_line section (stripped or built without -g)".into(),
            };
            let _ = line_table.set(Arc::new(LineTable::read(path, &file, None, missing)));
        }
        let (debug_source, debug_file) = match &debug {
            Some(d) => (d.via, Some(d.path.clone())),
            None if inline => (DebugSource::Inline, None),
            None => (DebugSource::None, None),
        };
        let has_types = inline || debug.is_some();
        let build_id = file.build_id().ok().flatten().map(<[u8]>::to_vec);
        let eh_frame = file
            .section_by_name(".eh_frame")
            .and_then(|s| Some((s.data().ok()?.to_vec(), s.address())));
        let text_addr = file
            .section_by_name(".text")
            .map(|s| s.address())
            .unwrap_or(0);
        let (data_relocs, copy_relocs) = data_relocations(&file);
        Ok(Self {
            path: path.to_string(),
            segments,
            image_end,
            syms,
            debug_data,
            by_name,
            by_short,
            tls,
            data_relocs,
            copy_relocs,
            unit_paths: std::sync::OnceLock::new(),
            symbolic: binds_symbolically(&file),
            sections,
            line_table,
            pending_lines,
            lines_warming: AtomicBool::new(false),
            build_id,
            debug_source,
            debug_file,
            debug_lookup,
            has_types,
            little_endian,
            elf32,
            eh_frame,
            text_addr,
        })
    }

    /// Whether a new parse would read the same debug file: no candidate it looked at
    /// appeared, changed or went away since.
    fn debug_still_current(&self) -> bool {
        self.debug_lookup
            .as_ref()
            .is_none_or(|lookup| lookup.still_current())
    }

    /// `debug_info_status` row: where this module's DWARF comes from and what is missing.
    fn debug_status(&self, main: bool) -> Value {
        let lookup = self.debug_lookup.as_deref();
        let rejected: Vec<Value> = lookup
            .into_iter()
            .flat_map(|l| l.rejected())
            .map(|c| json!({ "path": c.path, "via": c.via.as_str(), "reason": c.rejected }))
            .collect();
        let has_lines = !self.line_table().lines.is_empty();
        let note = match (&self.line_table().dwarf_error, lookup) {
            (Some(p), _) if !p.missing => Some(p.text.clone()),
            (_, Some(l)) if self.debug_source == DebugSource::None => {
                Some(l.missing_reason(".debug_info"))
            }
            (Some(p), _) => Some(p.text.clone()),
            _ => None,
        };
        // A `.debug_info` section only counts once every unit's header and root DIE
        // parse: a debug file whose CRC matches can still hold corrupt DWARF. Kept per
        // file while the debug lookup would find the same files (#873).
        let readable = self.has_types.then(|| {
            let current = lookup.is_none_or(DebugLookup::still_current);
            readable_debug_info(&self.path, current)
        });
        let types_error = readable.as_ref().and_then(|r| r.result.clone().err());
        let dwz_alt = readable.and_then(|r| r.dwz_alt);
        let note = match (&types_error, note) {
            (Some(e), None) => Some(format!("debug info present but unreadable: {e}")),
            (Some(e), Some(n)) => Some(format!("{n}; debug info present but unreadable: {e}")),
            (None, n) => n,
        };
        // A file stamped in the future (#913) settles by Petard's clock: say so.
        let ahead = std::iter::once(self.path.as_str())
            .chain(self.debug_file.as_deref())
            .find_map(|p| stamp_ahead(p).map(|a| (p, a)));
        let note = match (ahead, note) {
            (Some((p, (which, d))), n) => {
                let future = format!(
                    "{p} has a {which} {}s ahead of this host's clock: type lookups take its \
                     bytes as settled once its size, mtime and ctime have stayed the same \
                     for {}s by Petard's clock, counted from the first lookup after every \
                     stamp not in the future has settled (until then each lookup reads it \
                     afresh, reusing a type index for up to {}s after it was built)",
                    d.as_secs(),
                    SETTLE_WHOLE_SECONDS.as_secs(),
                    UNSETTLED_INDEX_TTL.as_secs()
                );
                Some(n.map_or(future.clone(), |n| format!("{n}; {future}")))
            }
            (None, n) => n,
        };
        // dwz (#873): what it moved to the shared file is not loaded, so say so.
        let note = match (&dwz_alt, note) {
            (Some(alt), n) => {
                let dwz = format!(
                    "dwz-compressed: types and names moved to the shared file {alt} \
                     (.gnu_debugaltlink) are not loaded, so lookups can miss them"
                );
                Some(n.map_or(dwz.clone(), |n| format!("{n}; {dwz}")))
            }
            (None, n) => n,
        };
        json!({
            "path": self.path,
            "main": main,
            "build_id": self.build_id.as_deref().map(hex::encode),
            "debug_source": self.debug_source.as_str(),
            "debug_file": self.debug_file,
            "has_lines": has_lines,
            "has_types": self.has_types && types_error.is_none(),
            "dwz_alt": dwz_alt,
            "rejected": rejected,
            "note": note,
        })
    }

    /// Symbol covering a link-time address: `(name, offset)`.
    fn symbol_at(&self, addr: u64) -> Option<(&Sym, u64)> {
        let idx = self.syms.partition_point(|s| s.addr <= addr);
        // Walk back over symbols that start at or before `addr` (nested/aliased).
        for s in self.syms[..idx].iter().rev().take(8) {
            let off = addr - s.addr;
            if (s.size > 0 && off < s.size) || (s.size == 0 && off == 0) {
                return Some((s, off));
            }
        }
        None
    }

    /// Name of the loaded section (`.text`, `.rodata`, `.bss`, ...) covering a link-time address.
    fn section_at(&self, addr: u64) -> Option<&str> {
        let idx = self.sections.partition_point(|s| s.0 <= addr);
        let (start, size, name) = self.sections.get(idx.checked_sub(1)?)?;
        (addr - start < *size).then_some(name.as_str())
    }

    /// Highest link-time address at or below `addr` known to start an instruction: a
    /// function symbol or a DWARF line-table row.
    fn known_insn_start_at_or_before(&self, addr: u64) -> Option<u64> {
        let idx = self.syms.partition_point(|s| s.addr <= addr);
        let sym = self.syms[..idx]
            .iter()
            .rev()
            .find(|s| s.func)
            .map(|s| s.addr);
        let idx = self.line_table().lines.partition_point(|r| r.addr <= addr);
        let row = self.line_table().lines[..idx]
            .iter()
            .rev()
            .find(|r| !r.end_sequence)
            .map(|r| r.addr);
        sym.max(row)
    }

    /// `(file, line)` for a link-time address from the DWARF line table.
    fn line_at(&self, addr: u64) -> Option<(&str, u32)> {
        line_in(self.line_table(), addr)
    }

    /// Index of the symbol named `name`: demangled, mangled, or a C++ name without
    /// parameters when only one signature has it. With `file`, only symbols whose entry
    /// line is in that source file count. `bias` places the addresses an ambiguity lists.
    fn find_by_name(&self, name: &str, file: Option<&str>, bias: u64) -> Result<Option<usize>> {
        let in_file = |ids: &[usize]| -> Vec<usize> {
            ids.iter()
                .copied()
                .filter(|&i| file.is_none_or(|f| self.defined_in(i, f)))
                .collect()
        };
        // None of that name in `file`: symbols whose short name it is may be (#876).
        let named = self
            .by_name
            .get(name)
            .map(|ids| in_file(ids))
            .filter(|ids| !ids.is_empty());
        if let Some(ids) = named {
            // The name is also the short name of symbols elsewhere (`g_dup` for another
            // unit's `g_dup[abi:cxx11]`, #876): a bare name may mean either, so it is
            // ambiguous unless it is one's mangled name.
            let at = |i: usize| self.syms[i].addr;
            let elsewhere: Vec<usize> = self
                .by_short
                .get(name)
                .map(|short| in_file(short))
                .unwrap_or_default()
                .into_iter()
                .filter(|&i| !ids.iter().any(|&j| at(j) == at(i)))
                .collect();
            let mangled = ids
                .iter()
                .any(|&i| self.syms[i].mangled.as_deref() == Some(name));
            if !elsewhere.is_empty() && !mangled {
                let all: Vec<usize> = ids.iter().copied().chain(elsewhere).collect();
                let mut addrs: Vec<u64> = all.iter().map(|&i| at(i)).collect();
                addrs.sort_unstable();
                addrs.dedup();
                bail!("{}", self.ambiguity(name, &all, &addrs, bias));
            }
            return self.pick(name, &ids, bias).map(Some);
        }
        let Some(ids) = self.by_short.get(name) else {
            return Ok(None);
        };
        let mut full: Vec<&str> = in_file(ids)
            .iter()
            .map(|&i| self.syms[i].name.as_str())
            .collect();
        full.sort_unstable();
        full.dedup();
        match full[..] {
            [] => Ok(None),
            [one] => self.find_by_name(one, file, bias),
            _ => bail!(
                "{name} is overloaded: {}; pass the full signature or the mangled name",
                full.join(", ")
            ),
        }
    }

    /// Whether symbol `i` starts at a line of source file `file` (matched by path suffix).
    /// Every line-table sequence starting at its address counts: identical code folding
    /// (`-Wl,--icf=all`) keeps one copy, and each folded unit's sequence points at it.
    /// Data has no line rows: a data symbol is defined in `file` when the DWARF variable at
    /// its address belongs to the compilation unit of that source file (#876).
    fn defined_in(&self, i: usize, file: &str) -> bool {
        let addr = self.syms[i].addr;
        if !self.syms[i].func {
            return dwarf_types::variable_unit_at(&self.path, addr)
                .is_some_and(|(_, joined)| path_matches(&joined, file));
        }
        let in_file = |row: &LineRow| {
            !row.end_sequence
                && row.line != 0
                && self
                    .line_table()
                    .files
                    .get(row.file as usize)
                    .is_some_and(|path| path_matches(path, file))
        };
        let first = self.line_table().lines.partition_point(|r| r.addr < addr);
        self.line_table().lines[first..]
            .iter()
            .take_while(|r| r.addr == addr)
            .any(in_file)
            || line_row_at(&self.line_table().lines, addr).is_some_and(in_file)
    }

    /// Whether the line table names source file `file` (matched by path suffix).
    fn has_source_file(&self, file: &str) -> bool {
        self.line_table()
            .files
            .iter()
            .any(|path| path_matches(path, file))
    }

    /// Whether a compilation unit of this module was compiled from `file` (#881): a file
    /// of data only has no line rows. The unit paths are read once per module, as a miss
    /// walks every unit.
    fn has_unit_named(&self, file: &str) -> bool {
        self.unit_paths
            .get_or_init(|| dwarf_types::unit_paths(&self.path))
            .iter()
            .any(|path| path_matches(path, file))
    }

    /// One row per address of the symbols named `name`, as [`Self::find_by_name`] matches
    /// them (overloads included), in [`Self::copy_row`] form.
    fn copies(&self, name: &str, file: Option<&str>, bias: u64) -> Vec<String> {
        let ids = self
            .by_name
            .get(name)
            .or_else(|| self.by_short.get(name))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let ids: Vec<usize> = ids
            .iter()
            .copied()
            .filter(|&i| file.is_none_or(|f| self.defined_in(i, f)))
            .collect();
        let mut addrs: Vec<u64> = ids.iter().map(|&i| self.syms[i].addr).collect();
        addrs.sort_unstable();
        addrs.dedup();
        addrs
            .iter()
            .map(|&a| self.copy_row(&ids, a, bias))
            .collect()
    }

    /// `0x.. raw = raw (a.cpp:3)`: the symbols of `ids` at link-time address `a`, placed
    /// by `bias`.
    fn copy_row(&self, ids: &[usize], a: u64, bias: u64) -> String {
        let raws: Vec<&str> = ids
            .iter()
            .filter(|&&i| self.syms[i].addr == a)
            .map(|&i| self.syms[i].raw())
            .collect();
        let mut row = format!("0x{:x} {}", a.wrapping_add(bias), raws.join(" = "));
        if let Some((file, line)) = self.line_at(a) {
            row.push_str(&format!(" ({}:{line})", short_path(file)));
        }
        row
    }

    /// One of the symbols named `name`: the one whose mangled name it is, else the sized
    /// definition. A name at several addresses is ambiguous when it is a C++ signature (a
    /// deleting and a complete destructor) or file-local (`static` functions and anonymous
    /// namespaces of different translation units share even their mangled name).
    fn pick(&self, name: &str, ids: &[usize], bias: u64) -> Result<usize> {
        let exact: Vec<usize> = ids
            .iter()
            .copied()
            .filter(|&i| self.syms[i].mangled.as_deref() == Some(name))
            .collect();
        let ids = if exact.is_empty() { ids } else { &exact[..] };
        let mut addrs: Vec<u64> = ids.iter().map(|&i| self.syms[i].addr).collect();
        addrs.dedup();
        let all_cpp = ids.iter().all(|&i| self.syms[i].cpp);
        let any_local = ids.iter().any(|&i| self.syms[i].local);
        if addrs.len() > 1 && (all_cpp || any_local) {
            bail!("{}", self.ambiguity(name, ids, &addrs, bias));
        }
        Ok(ids
            .iter()
            .copied()
            .find(|&i| self.syms[i].size > 0)
            .unwrap_or(ids[0]))
    }

    /// `name is at 2 addresses: 0x.. raw (a.cpp:3), 0x.. raw (b.cpp:3); pass ...`, offering
    /// the mangled name only when it tells the addresses apart.
    fn ambiguity(&self, name: &str, ids: &[usize], addrs: &[u64], bias: u64) -> String {
        let raws_at = |a: u64| -> Vec<&str> {
            ids.iter()
                .filter(|&&i| self.syms[i].addr == a)
                .map(|&i| self.syms[i].raw())
                .collect()
        };
        let rows: Vec<String> = addrs.iter().map(|&a| self.copy_row(ids, a, bias)).collect();
        let mangled_differs = addrs.iter().all(|&a| {
            raws_at(a)
                .iter()
                .all(|raw| addrs.iter().filter(|&&b| raws_at(b).contains(raw)).count() == 1)
        });
        let mut ways = Vec::new();
        if mangled_differs {
            ways.push("the mangled name".to_string());
        }
        let unit_of = |a: u64| {
            let data = ids
                .iter()
                .any(|&i| self.syms[i].addr == a && !self.syms[i].func);
            match data {
                // Data has no line rows: its DWARF variable's unit names the file (#876).
                true => dwarf_types::variable_unit_at(&self.path, a).map(|(name, _)| name),
                false => self.line_at(a).map(|(file, _)| file.to_string()),
            }
        };
        if let Some(file) = addrs.iter().find_map(|&a| unit_of(a)) {
            ways.push(format!(
                "a file-qualified name like {}:{name}",
                basename(&file)
            ));
        }
        ways.push("a file:line".to_string());
        ways.push("an address".to_string());
        let last = ways.pop().unwrap_or_default();
        format!(
            "{name} is at {} addresses: {}; pass {}, or {last}",
            addrs.len(),
            capped_list(&rows, ", "),
            ways.join(", ")
        )
    }

    /// Lowest statement address for `file:line`, matching the file by path suffix.
    fn addr_for_line(&self, file: &str, line: u32) -> Option<u64> {
        let file_ids: Vec<u32> = self
            .line_table()
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| path_matches(f, file))
            .map(|(i, _)| i as u32)
            .collect();
        if file_ids.is_empty() {
            return None;
        }
        let pick = |stmt_only: bool| {
            self.line_table()
                .lines
                .iter()
                .filter(|r| {
                    !r.end_sequence
                        && r.line == line
                        && (!stmt_only || r.is_stmt)
                        && file_ids.contains(&r.file)
                })
                .map(|r| r.addr)
                .min()
        };
        pick(true).or_else(|| pick(false))
    }

    /// Bias for a mapping of this file that starts at `start` with file offset `offset`.
    fn bias_for(&self, start: u64, offset: u64) -> Option<u64> {
        let (_, vaddr) = self.segments.iter().find(|(off, _)| *off == offset)?;
        Some(start.wrapping_sub(*vaddr))
    }
}

/// `ElfInfo::data_relocs` and `ElfInfo::copy_relocs` of an x86-64 ELF.
type DataRelocs = (HashMap<String, Vec<(u64, i64)>>, HashMap<String, Vec<u64>>);

fn data_relocations(file: &object::File<'_>) -> DataRelocs {
    use object::{ObjectSymbolTable, RelocationFlags, RelocationTarget};
    const R_X86_64_64: u32 = 1;
    const R_X86_64_COPY: u32 = 5;
    const R_X86_64_GLOB_DAT: u32 = 6;
    let mut out: HashMap<String, Vec<(u64, i64)>> = HashMap::new();
    let mut copies: HashMap<String, Vec<u64>> = HashMap::new();
    if file.architecture() != object::Architecture::X86_64 {
        return (out, copies);
    }
    let (Some(relocs), Some(dynsym)) = (file.dynamic_relocations(), file.dynamic_symbol_table())
    else {
        return (out, copies);
    };
    for (offset, reloc) in relocs {
        let RelocationFlags::Elf { r_type } = reloc.flags() else {
            continue;
        };
        if !matches!(r_type.0, R_X86_64_64 | R_X86_64_COPY | R_X86_64_GLOB_DAT) {
            continue;
        }
        let RelocationTarget::Symbol(index) = reloc.target() else {
            continue;
        };
        let Some(name) = dynsym
            .symbol_by_index(index)
            .ok()
            .and_then(|sym| sym.name().ok().map(str::to_string))
        else {
            continue;
        };
        if r_type.0 == R_X86_64_COPY {
            copies.entry(name.clone()).or_default().push(offset);
        }
        out.entry(name).or_default().push((offset, reloc.addend()));
    }
    (out, copies)
}

/// Whether the `.dynamic` section of a 64-bit little-endian ELF sets `DT_SYMBOLIC` or
/// `DF_SYMBOLIC` in `DT_FLAGS` (`-Wl,-Bsymbolic`).
fn binds_symbolically(file: &object::File<'_>) -> bool {
    const DT_NULL: i64 = 0;
    const DT_SYMBOLIC: i64 = 16;
    const DT_FLAGS: i64 = 30;
    const DF_SYMBOLIC: u64 = 2;
    if !file.is_64() || !file.is_little_endian() {
        return false;
    }
    let Some(data) = file.section_by_name(".dynamic").and_then(|s| s.data().ok()) else {
        return false;
    };
    for entry in data.chunks_exact(16) {
        let tag = i64::from_le_bytes(entry[..8].try_into().unwrap_or_default());
        let val = u64::from_le_bytes(entry[8..].try_into().unwrap_or_default());
        match tag {
            DT_NULL => break,
            DT_SYMBOLIC => return true,
            DT_FLAGS if val & DF_SYMBOLIC != 0 => return true,
            _ => {}
        }
    }
    false
}

/// Function and data symbols of `symbols` (`(in .dynsym, symbol)`) into `syms`, and the
/// raw and demangled names of thread-local ones into `tls`.
fn add_symbols<'d: 'f, 'f>(
    symbols: impl Iterator<Item = (bool, object::Symbol<'d, 'f>)>,
    syms: &mut Vec<Sym>,
    tls: &mut HashSet<String>,
) {
    for (in_dynsym, sym) in symbols {
        let func = match sym.kind() {
            SymbolKind::Text => true,
            SymbolKind::Data => false,
            SymbolKind::Tls => {
                if let Ok(raw) = sym.name() {
                    if !raw.is_empty() && !sym.is_undefined() {
                        tls.insert(Sym::new(raw, 0, 0, false).name);
                        tls.insert(raw.to_string());
                    }
                }
                continue;
            }
            _ => continue,
        };
        if sym.address() == 0 || sym.is_undefined() {
            continue;
        }
        let Ok(raw) = sym.name() else { continue };
        if raw.is_empty() {
            continue;
        }
        let mut s = Sym::new(raw, sym.address(), sym.size(), func);
        s.local = sym.is_local();
        let visibility = match sym.flags() {
            object::SymbolFlags::Elf { st_other, .. } => Some(st_other.visibility()),
            _ => None,
        };
        s.exported =
            in_dynsym && !s.local && visibility.is_none_or(|v| v == object::elf::STV_DEFAULT);
        syms.push(s);
    }
}

/// One `name@plt` symbol per x86-64 PLT stub (`.plt`, `.plt.sec`, `.plt.got`): each stub's
/// `jmp [rip+GOT]` names the import whose JUMP_SLOT/GLOB_DAT relocation fills that slot.
/// `.plt` entry 0 (the lazy resolver) jumps through an unrelocated slot and stays unnamed.
fn plt_stubs(file: &object::File<'_>) -> Vec<Sym> {
    use iced_x86::{Decoder, DecoderOptions, FlowControl};
    use object::elf::{R_X86_64_GLOB_DAT, R_X86_64_JUMP_SLOT};
    use object::read::elf::SectionHeader;
    use object::{ObjectSymbolTable, RelocationFlags, RelocationTarget};
    let object::File::Elf64(elf) = file else {
        return Vec::new();
    };
    if file.architecture() != object::Architecture::X86_64 {
        return Vec::new();
    }
    let (Some(relocs), Some(dynsyms)) = (file.dynamic_relocations(), file.dynamic_symbol_table())
    else {
        return Vec::new();
    };
    let mut slots: HashMap<u64, String> = HashMap::new();
    for (slot, reloc) in relocs {
        let RelocationFlags::Elf { r_type } = reloc.flags() else {
            continue;
        };
        let RelocationTarget::Symbol(idx) = reloc.target() else {
            continue;
        };
        if r_type != R_X86_64_JUMP_SLOT && r_type != R_X86_64_GLOB_DAT {
            continue;
        }
        if let Some(name) = dynsyms
            .symbol_by_index(idx)
            .ok()
            .and_then(|s| s.name().ok().map(str::to_string))
            .filter(|n| !n.is_empty())
        {
            slots.insert(slot, name);
        }
    }
    let mut out = Vec::new();
    for name in [".plt", ".plt.sec", ".plt.got"] {
        let Some(section) = elf.section_by_name(name) else {
            continue;
        };
        let Ok(bytes) = section.data() else { continue };
        let base = section.address();
        let entsize = match section.elf_section_header().sh_entsize(elf.endian()) {
            n if n.is_power_of_two() => n,
            _ => 16,
        };
        let mut decoder = Decoder::with_ip(64, bytes, base, DecoderOptions::NONE);
        for insn in &mut decoder {
            if insn.flow_control() != FlowControl::IndirectBranch
                || !insn.is_ip_rel_memory_operand()
            {
                continue;
            }
            let Some(import) = slots.get(&insn.ip_rel_memory_address()) else {
                continue;
            };
            let target = Sym::new(
                import,
                base + ((insn.ip() - base) & !(entsize - 1)),
                entsize,
                true,
            );
            out.push(Sym {
                name: format!("{}@plt", target.name),
                mangled: target.mangled.map(|m| format!("{m}@plt")),
                short: None,
                cpp: false,
                ..target
            });
        }
    }
    out
}

/// Sections the line table reads: unit headers (for `comp_dir` and string bases), the line
/// programs and the strings they name. Location lists, ranges and type units are skipped.
const LINE_TABLE_SECTIONS: &[gimli::SectionId] = &[
    gimli::SectionId::DebugInfo,
    gimli::SectionId::DebugAbbrev,
    gimli::SectionId::DebugLine,
    gimli::SectionId::DebugLineStr,
    gimli::SectionId::DebugStr,
    gimli::SectionId::DebugStrOffsets,
    gimli::SectionId::DebugAddr,
];

fn read_line_table(
    file: &object::File<'_>,
    little_endian: bool,
) -> Result<(Vec<String>, Vec<LineRow>)> {
    let sections = dwarf_sections(file, Some(LINE_TABLE_SECTIONS))?;
    let dwarf = borrow_dwarf(&sections, little_endian);
    read_line_rows(&dwarf).with_context(|| format!("DWARF unreadable ({})", dwarf_storage(file)))
}

/// `.debug_line` rows of every unit, with file names interned.
/// File indexes past this (a corrupt line program) are looked up again on every row.
const MAX_CACHED_FILE_INDEX: usize = 1 << 16;

fn read_line_rows(dwarf: &gimli::Dwarf<Reader<'_>>) -> Result<(Vec<String>, Vec<LineRow>)> {
    let mut files: Vec<String> = Vec::new();
    let mut interned: HashMap<String, u32> = HashMap::new();
    let mut rows_out = Vec::new();
    let mut units = dwarf.units();
    while let Some(header) = units.next().context(".debug_info unit header")? {
        let unit = dwarf.unit(header).context(".debug_info unit")?;
        let Some(program) = unit.line_program.clone() else {
            continue;
        };
        let comp_dir = unit
            .comp_dir
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        // By file index (small and dense): a hash lookup per row dominated reading glibc's
        // 290k rows (#433).
        let mut file_cache: Vec<Option<u32>> = Vec::new();
        let mut sequence = Vec::new();
        let mut rows = program.rows();
        while let Some((header, row)) = rows.next_row().context(".debug_line program")? {
            let index = usize::try_from(row.file_index()).unwrap_or(usize::MAX);
            let file_id = match file_cache.get(index).copied().flatten() {
                Some(id) => id,
                None => {
                    let Some(entry) = row.file(header) else {
                        // The end row still closes its sequence; its file is never read.
                        if row.end_sequence() {
                            sequence.push(LineRow {
                                addr: row.address(),
                                file: 0,
                                line: 0,
                                is_stmt: false,
                                end_sequence: true,
                                sequence_end: u64::MAX,
                            });
                            push_sequence(&mut rows_out, &mut sequence);
                        }
                        continue;
                    };
                    let name = dwarf
                        .attr_string(&unit, entry.path_name())
                        .context(".debug_line file name")?
                        .to_string_lossy()
                        .into_owned();
                    let dir = match entry.directory(header) {
                        Some(d) => dwarf
                            .attr_string(&unit, d)
                            .context(".debug_line directory")?
                            .to_string_lossy()
                            .into_owned(),
                        None => String::new(),
                    };
                    let path = join_dwarf_path(&comp_dir, &dir, &name);
                    let next = files.len() as u32;
                    let id = *interned.entry(path.clone()).or_insert_with(|| {
                        files.push(path);
                        next
                    });
                    if index < MAX_CACHED_FILE_INDEX {
                        if file_cache.len() <= index {
                            file_cache.resize(index + 1, None);
                        }
                        file_cache[index] = Some(id);
                    }
                    id
                }
            };
            sequence.push(LineRow {
                addr: row.address(),
                file: file_id,
                line: row.line().map(|l| l.get() as u32).unwrap_or(0),
                is_stmt: row.is_stmt(),
                end_sequence: row.end_sequence(),
                sequence_end: u64::MAX,
            });
            if row.end_sequence() {
                push_sequence(&mut rows_out, &mut sequence);
            }
        }
        push_sequence(&mut rows_out, &mut sequence);
    }
    rows_out.sort_by_key(|r| (r.addr, !r.end_sequence));
    Ok((files, rows_out))
}

/// Moves one line-table sequence into `out`, each row tagged with the sequence's end.
/// Rows at the end address cover no instruction: gcc -O2 leaves one at the end of
/// `main`'s `.text.startup` sequence, which would otherwise lend its line to the crt
/// `_start` placed right after it. A sequence cut off before its end_sequence row keeps
/// an open end.
fn push_sequence(out: &mut Vec<LineRow>, sequence: &mut Vec<LineRow>) {
    let end = match sequence.last() {
        Some(last) if last.end_sequence => last.addr,
        _ => u64::MAX,
    };
    out.extend(
        sequence
            .drain(..)
            .filter(|r| r.end_sequence || r.addr < end)
            .map(|r| LineRow {
                sequence_end: end,
                ..r
            }),
    );
}

/// Line-table row covering link-time `addr`: the closest row at or before it, when that
/// row has a line and `addr` is still inside the row's sequence.
fn line_row_at(lines: &[LineRow], addr: u64) -> Option<&LineRow> {
    let idx = lines.partition_point(|r| r.addr <= addr);
    let row = lines.get(idx.checked_sub(1)?)?;
    (!row.end_sequence && row.line != 0 && addr < row.sequence_end).then_some(row)
}

/// Decompressed size above which one DWARF section is refused. The size comes from the
/// section's compression header, which nothing validates.
const MAX_DWARF_SECTION_BYTES: u64 = 256 << 20;
/// Decompressed bytes allowed across all DWARF sections of one file.
const MAX_DWARF_TOTAL_BYTES: u64 = 1 << 30;

/// The DWARF sections of `file` (all, or only `wanted`), decompressed when they are
/// `SHF_COMPRESSED` (zlib or zstd) or GNU `.zdebug_*`. A missing section is empty.
fn dwarf_sections<'d>(
    file: &object::File<'d>,
    wanted: Option<&[gimli::SectionId]>,
) -> Result<gimli::DwarfSections<Cow<'d, [u8]>>> {
    let mut budget = MAX_DWARF_TOTAL_BYTES;
    gimli::DwarfSections::load(|id| {
        if wanted.is_some_and(|w| !w.contains(&id)) {
            return Ok(Cow::Borrowed(&[][..]));
        }
        match file.section_by_name(id.name()) {
            Some(section) => dwarf_section_bytes(&section, &mut budget),
            None => Ok(Cow::Borrowed(&[][..])),
        }
    })
}

fn borrow_dwarf<'a>(
    sections: &'a gimli::DwarfSections<Cow<'_, [u8]>>,
    little_endian: bool,
) -> gimli::Dwarf<Reader<'a>> {
    let endian = if little_endian {
        gimli::RunTimeEndian::Little
    } else {
        gimli::RunTimeEndian::Big
    };
    sections.borrow(|s| gimli::EndianSlice::new(s, endian))
}

/// One section's bytes, decompressed within `budget` (reduced by what it takes).
fn dwarf_section_bytes<'d>(
    section: &object::Section<'d, '_>,
    budget: &mut u64,
) -> Result<Cow<'d, [u8]>> {
    let name = section.name().unwrap_or("<unnamed>");
    let compressed = section
        .compressed_data()
        .map_err(|e| anyhow!("{name}: bad compression header: {e}"))?;
    if compressed.format == object::CompressionFormat::None {
        return Ok(Cow::Borrowed(compressed.data));
    }
    let size = check_uncompressed_size(name, compressed.uncompressed_size, *budget)?;
    let format = compression_name(compressed.format);
    let out = match compressed.format {
        object::CompressionFormat::Zlib => inflate_zlib(compressed.data, size),
        object::CompressionFormat::Zstandard => decode_zstd(compressed.data, size),
        _ => Err(anyhow!("unsupported compression")),
    }
    .map_err(|e| anyhow!("{name} is compressed with {format} and failed to decompress: {e:#}"))?;
    *budget -= size as u64;
    Ok(Cow::Owned(out))
}

/// The claimed decompressed size, if it is within the per-section cap and `budget`.
fn check_uncompressed_size(name: &str, size: u64, budget: u64) -> Result<usize> {
    if size > MAX_DWARF_SECTION_BYTES {
        bail!(
            "{name} claims {size} bytes uncompressed, over the {MAX_DWARF_SECTION_BYTES}-byte \
             limit per DWARF section"
        );
    }
    if size > budget {
        bail!(
            "{name} claims {size} bytes uncompressed, past the {MAX_DWARF_TOTAL_BYTES}-byte \
             limit for all DWARF sections of one file"
        );
    }
    Ok(size as usize)
}

/// First allocation for a decompressed section: the claimed size is not trusted, so the
/// buffer grows only as real output arrives.
const FIRST_CHUNK: usize = 1 << 20;

/// zlib data that must end (with a valid adler32) at exactly `size` bytes. `object` accepts
/// a stream that stops early or fails its checksum once it has produced the claimed size.
fn inflate_zlib(data: &[u8], size: usize) -> Result<Vec<u8>> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut z = Decompress::new(true);
    let mut out = Vec::with_capacity(size.min(FIRST_CHUNK));
    loop {
        if out.len() == out.capacity() {
            // One byte past `size` is room to notice a stream that inflates too far.
            let room = (size + 1 - out.len()).min(out.capacity().max(FIRST_CHUNK));
            out.reserve_exact(room);
        }
        let before = (z.total_in(), z.total_out());
        let input = &data[z.total_in() as usize..];
        let status = z.decompress_vec(input, &mut out, FlushDecompress::None)?;
        if out.len() > size {
            bail!("inflates past the {size} bytes its header claims");
        }
        match status {
            Status::StreamEnd => break,
            _ if (z.total_in(), z.total_out()) == before => {
                bail!("the zlib stream ends early, after {} bytes", out.len())
            }
            _ => {}
        }
    }
    if out.len() != size {
        bail!(
            "inflates to {} bytes, not the {size} its header claims",
            out.len()
        );
    }
    Ok(out)
}

/// zstd frames that must decode to exactly `size` bytes, each matching its content
/// checksum when it carries one.
fn decode_zstd(mut data: &[u8], size: usize) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut out = Vec::with_capacity(size.min(FIRST_CHUNK));
    while !data.is_empty() {
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(&mut data)
            .map_err(|e| anyhow!("bad zstd frame: {e}"))?;
        let left = (size + 1 - out.len()) as u64;
        (&mut decoder).take(left).read_to_end(&mut out)?;
        if out.len() > size {
            bail!("decodes past the {size} bytes its header claims");
        }
        let frame = decoder.into_frame_decoder();
        if !frame.is_finished() {
            bail!("the zstd frame ends early, after {} bytes", out.len());
        }
        if let Some(stored) = frame.get_checksum_from_data() {
            if frame.get_calculated_checksum() != Some(stored) {
                bail!("zstd content checksum mismatch");
            }
        }
    }
    if out.len() != size {
        bail!(
            "decodes to {} bytes, not the {size} its header claims",
            out.len()
        );
    }
    Ok(out)
}

fn compression_name(format: object::CompressionFormat) -> &'static str {
    match format {
        object::CompressionFormat::None => "nothing",
        object::CompressionFormat::Zlib => "zlib",
        object::CompressionFormat::Zstandard => "zstd",
        _ => "an unknown format",
    }
}

/// How the DWARF sections of `file` are stored, for error messages: `uncompressed`, or
/// `.debug_info, .debug_line compressed with zlib`.
fn dwarf_storage(file: &object::File<'_>) -> String {
    let mut by_format: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for section in file.sections() {
        let Ok(name) = section.name() else { continue };
        if !(name.starts_with(".debug_") || name.starts_with(".zdebug_")) {
            continue;
        }
        let format = match section.compressed_file_range() {
            Ok(r) if r.format == object::CompressionFormat::None => continue,
            Ok(r) => compression_name(r.format),
            Err(_) => "a bad compression header",
        };
        by_format.entry(format).or_default().push(name);
    }
    if by_format.is_empty() {
        return "uncompressed".into();
    }
    let parts: Vec<String> = by_format
        .iter()
        .map(|(format, names)| format!("{} compressed with {format}", names.join(", ")))
        .collect();
    parts.join("; ")
}

/// `(file, line)` of a link-time address in `table`.
fn line_in(table: &LineTable, addr: u64) -> Option<(&str, u32)> {
    let row = line_row_at(&table.lines, addr)?;
    Some((table.files.get(row.file as usize)?.as_str(), row.line))
}

/// Holds every separate debug file's line table read at its start while a test keeps
/// it locked (#892).
#[cfg(test)]
pub static LINE_TABLE_HOLD: Mutex<()> = Mutex::new(());

/// Files whose DWARF failed to load, by path and stamp, so a broken file is not
/// decompressed again on every `frame_locals` or `type_layout` call.
type FailedDwarf = LruMap<(String, Stamp), String>;
static DWARF_FAILURES: std::sync::LazyLock<std::sync::Mutex<FailedDwarf>> =
    std::sync::LazyLock::new(|| Mutex::new(LruMap::new(MAX_REMEMBERED_FAILURES)));
const MAX_REMEMBERED_FAILURES: usize = 256;

/// A map of at most `cap` entries that, when full, drops the one used longest ago
/// (#873): a process with more modules than fit keeps the ones in use instead of losing
/// them all at once on the next insert.
pub(crate) struct LruMap<K, V> {
    map: HashMap<K, (V, u64)>,
    tick: u64,
    cap: usize,
}

impl<K: std::hash::Hash + Eq + Clone, V> LruMap<K, V> {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            tick: 0,
            cap: cap.max(1),
        }
    }

    /// The entry for `key`, now the most recently used.
    pub(crate) fn get(&mut self, key: &K) -> Option<&V> {
        self.tick += 1;
        let tick = self.tick;
        let (v, used) = self.map.get_mut(key)?;
        *used = tick;
        Some(v)
    }

    /// Sets `key`; when the map is full and `key` is new, the least recently used entry
    /// goes first.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.tick += 1;
        if self.map.len() >= self.cap && !self.map.contains_key(&key) {
            let oldest = self
                .map
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.map.remove(&k);
            }
        }
        self.map.insert(key, (value, self.tick));
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }
}

/// Runs `find` over the decompressed DWARF of `path`. `Ok(None)` is "not there"; when the
/// file uses split DWARF that becomes an error naming the `.dwo` file.
fn with_dwarf<T>(
    path: &str,
    find: impl FnOnce(&gimli::Dwarf<Reader<'_>>) -> Result<Option<T>>,
) -> Result<Option<T>> {
    with_identified_dwarf(path, |dwarf, _| find(dwarf))
}

/// A [`readable_debug_info`] answer (#873): for the module file as it was (`module`, no
/// build-id) and the DWARF file read (`dwarf`, the module itself or its debug file).
struct ReadableDwarf {
    module: DwarfFileId,
    dwarf: DwarfFileId,
    result: Readable,
}

/// What [`readable_debug_info`] found: whether every unit reads, and the dwz alt file the
/// DWARF names (`.gnu_debugaltlink`), whose shared types and strings are not loaded.
#[derive(Clone)]
struct Readable {
    result: std::result::Result<(), String>,
    dwz_alt: Option<String>,
}

/// [`readable_debug_info`] answers by module path: a check decompresses the whole DWARF
/// (~110 ms for glibc's debug file), and `debug_info_status` asks on every call.
static READABLE_DWARF: std::sync::LazyLock<Mutex<LruMap<String, ReadableDwarf>>> =
    std::sync::LazyLock::new(|| Mutex::new(LruMap::new(MAX_REMEMBERED_FAILURES)));
/// Answers [`readable_debug_info`] took from [`READABLE_DWARF`], for tests.
static READABLE_DWARF_HITS: AtomicU64 = AtomicU64::new(0);

/// How many [`readable_debug_info`] answers came from its cache.
#[cfg(test)]
pub fn readable_dwarf_hits() -> u64 {
    READABLE_DWARF_HITS.load(Ordering::Relaxed)
}

/// The remembered answer for `path`, while the module file and the DWARF file it read
/// are the same bytes (inode, size, mtime, ctime; the debug file's build-id was read with
/// it).
fn remembered_readable(path: &str, module: &DwarfFileId) -> Option<Readable> {
    let mut cache = READABLE_DWARF.lock().unwrap();
    let r = cache.get(&path.to_string())?;
    if r.module != *module {
        return None;
    }
    let meta = fs::metadata(&r.dwarf.path).ok()?;
    (DwarfFileId::new(&r.dwarf.path, &meta, r.dwarf.build_id.as_deref()) == r.dwarf)
        .then(|| r.result.clone())
}

/// Whether the DWARF of `path` (its separate debug file's, when it has one) reads: every
/// unit header parses, and so do every unit's abbreviations and root DIE (#873), so DWARF
/// corrupted past the first unit is not claimed as types. The answer is kept while the
/// files are unchanged and `lookup_current` (the debug lookup would find the same files).
fn readable_debug_info(path: &str, lookup_current: bool) -> Readable {
    let module = fs::metadata(path)
        .ok()
        .map(|meta| DwarfFileId::new(path, &meta, None));
    if let (Some(module), true) = (&module, lookup_current) {
        if let Some(answer) = remembered_readable(path, module) {
            READABLE_DWARF_HITS.fetch_add(1, Ordering::Relaxed);
            return answer;
        }
    }
    let mut read_from: Option<DwarfFileId> = None;
    let mut dwz_alt = None;
    let read = with_identified_dwarf(path, |dwarf, id| {
        read_from = id.cloned();
        dwz_alt = OpenDwarf::alt_link(dwarf);
        let mut units = dwarf.units();
        let mut count = 0usize;
        while let Some(header) = units.next()? {
            // The root DIE only: no line program, no further entries.
            let abbrevs = dwarf.abbreviations(&header)?;
            header.entries(&abbrevs).next_dfs()?;
            count += 1;
        }
        Ok(Some(count))
    });
    let result = Readable {
        result: match read {
            Ok(Some(0)) => Err("no compilation units".into()),
            Ok(_) => Ok(()),
            Err(e) => Err(format!("{e:#}")),
        },
        dwz_alt,
    };
    // Only bytes known to be the ones stat describes are remembered.
    if let (Some(module), Some(dwarf), true) = (module, read_from, lookup_current) {
        READABLE_DWARF.lock().unwrap().insert(
            path.to_string(),
            ReadableDwarf {
                module,
                dwarf,
                result: result.clone(),
            },
        );
    }
    result
}

/// Opens `path` for reading only when it is a regular file, symlinks followed: a FIFO,
/// device or directory is refused before it is opened, and the open itself does not
/// block (`O_NONBLOCK`), so one swapped in between is refused by its `fstat` instead of
/// wedging the session on a FIFO with no writer.
fn open_regular(path: &str) -> std::io::Result<(fs::File, fs::Metadata)> {
    let not_regular = || std::io::Error::other("not a regular file");
    if !fs::metadata(path)?.is_file() {
        return Err(not_regular());
    }
    let handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let meta = handle.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    Ok((handle, meta))
}

/// [`with_dwarf`] that also hands `find` the identity of the bytes read, or `None` when
/// the file changed while it was read.
fn with_identified_dwarf<T>(
    path: &str,
    find: impl FnOnce(&gimli::Dwarf<Reader<'_>>, Option<&DwarfFileId>) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let started = SystemTime::now();
    let (mut handle, meta) = open_regular(path).with_context(|| format!("read {path}"))?;
    let key = (path.to_string(), (meta.len(), meta.modified().ok()));
    if let Some(e) = DWARF_FAILURES.lock().unwrap().get(&key).cloned() {
        bail!("{e}");
    }
    let (data, unchanged) = read_unchanged(&mut handle, path, &meta, started)?;
    // Bytes read whole from a file that has not settled yet (#913): their stamps name
    // them for a while, so a lookup repeated meanwhile reuses their type index.
    let same = unchanged || read_whole(&handle, &meta, data.len());
    let file = object::File::parse(&*data).context("parse ELF")?;
    if file.section_by_name(".debug_info").is_none() {
        let known = unchanged.then_some(&meta);
        let (lookup, found) = debug_file::separate_debug_file(path, known, &file);
        let Some(debug) = found else {
            bail!(
                "{path} has no DWARF: {}",
                lookup.missing_reason(".debug_info")
            );
        };
        let debug_file = object::File::parse(&*debug.data).context("parse debug file")?;
        let key = (
            debug.path.clone(),
            (debug.meta.len(), debug.meta.modified().ok()),
        );
        if let Some(e) = DWARF_FAILURES.lock().unwrap().get(&key).cloned() {
            bail!("{e}");
        }
        let debug_id = DwarfFileId::new(
            &debug.path,
            &debug.meta,
            debug_file.build_id().ok().flatten(),
        );
        let settled = unchanged && debug.unchanged;
        let debug_same = debug.unchanged
            || fs::File::open(&debug.path)
                .is_ok_and(|h| read_whole(&h, &debug.meta, debug.data.len()));
        let unsettled = (!settled && same && debug_same).then(|| Unsettled {
            file: debug_id.clone(),
            only_future: (unchanged || only_future_unsettled(&meta, started))
                && (debug.unchanged || only_future_unsettled(&debug.meta, started)),
            read_past_tick: read_past_tick(&meta, started) && read_past_tick(&debug.meta, started),
        });
        let id = settled.then_some(debug_id);
        let shown = format!("{path} (debug file {})", debug.path);
        return dwarf_lookup(&shown, key, &debug_file, id, unsettled, find);
    }
    let file_id = DwarfFileId::new(path, &meta, file.build_id().ok().flatten());
    let unsettled = (!unchanged && same).then(|| Unsettled {
        file: file_id.clone(),
        only_future: only_future_unsettled(&meta, started),
        read_past_tick: read_past_tick(&meta, started),
    });
    let id = unchanged.then_some(file_id);
    dwarf_lookup(path, key, &file, id, unsettled, find)
}

/// Whether `handle` still has the stamps and size of `meta`, and `len` bytes were read
/// from it: the bytes are the ones `meta` describes, unless a write kept every stamp.
fn read_whole(handle: &fs::File, meta: &fs::Metadata, len: usize) -> bool {
    handle.metadata().is_ok_and(|after| {
        DwarfFileId::new("", &after, None) == DwarfFileId::new("", meta, None)
            && after.len() == len as u64
    })
}

/// The whole of `handle` (at `path`, whose metadata before the read is `meta`), and
/// whether those bytes are known to be the ones `meta` describes: the file did not change
/// while it was read and was left alone long enough before (#629).
fn read_unchanged(
    handle: &mut fs::File,
    path: &str,
    meta: &fs::Metadata,
    started: SystemTime,
) -> Result<(Vec<u8>, bool)> {
    let mut data = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    handle
        .read_to_end(&mut data)
        .with_context(|| format!("read {path}"))?;
    let unchanged = handle.metadata().ok().is_some_and(|after| {
        DwarfFileId::new(path, &after, None) == DwarfFileId::new(path, meta, None)
            && after.len() == data.len() as u64
            && (settled(meta, started) || future_stamps_settled(meta, started))
    });
    Ok((data, unchanged))
}

/// Runs `find` over the DWARF of `file` (named `path` in errors; `key` remembers a
/// failure to load it), identified as `id`.
fn dwarf_lookup<T>(
    path: &str,
    key: (String, Stamp),
    file: &object::File<'_>,
    id: Option<DwarfFileId>,
    unsettled: Option<Unsettled>,
    find: impl FnOnce(&gimli::Dwarf<Reader<'_>>, Option<&DwarfFileId>) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let sections = match open_dwarf(path, file) {
        Ok(sections) => sections,
        Err(e) => {
            DWARF_FAILURES.lock().unwrap().insert(key, format!("{e:#}"));
            return Err(e);
        }
    };
    let dwarf = borrow_dwarf(&sections, file.is_little_endian());
    // The shared file matters only when the DWARF refers into it: a link alone (one
    // `objcopy --add-gnu-debugaltlink` put there) blames no miss on dwz.
    let alt = dwz_alt_link(file).filter(|_| {
        use gimli::Section;
        abbrevs_use_alt_forms(dwarf.debug_abbrev.reader().slice())
    });
    let found = {
        let _open = OpenDwarf::enter(&dwarf, id.as_ref(), alt.clone());
        OpenDwarf::set_unsettled(&dwarf, unsettled);
        find(&dwarf, id.as_ref())
    };
    if !matches!(found, Ok(Some(_))) {
        if let Some(dwo) = split_dwarf_name(&dwarf) {
            bail!(
                "{path} uses split DWARF ({dwo}), which is not supported: its types and \
                 variables are in .dwo files Petard does not load"
            );
        }
    }
    let missed = !matches!(found, Ok(Some(_)));
    let found =
        found.with_context(|| format!("DWARF of {path} unreadable ({})", dwarf_storage(file)));
    // dwz (#873): a miss may be in the shared file, which is not loaded; say so.
    match alt.filter(|_| missed) {
        Some(alt) => Err(match found {
            Ok(_) => anyhow!(dwz_miss(path, &alt)),
            Err(e) => e.context(dwz_miss(path, &alt)),
        }),
        None => found,
    }
}

/// Why a lookup in a dwz-compressed file can miss what is there.
fn dwz_miss(path: &str, alt: &str) -> String {
    format!(
        "{path} uses dwz, which is not supported: types and names it moved to the shared \
         file {alt} (.gnu_debugaltlink) are not loaded, so they are not found"
    )
}

/// Waits until `path` has been left alone long enough for its stamps to tell its bytes
/// apart ([`settled`]), so a lookup knows its identity and keeps what it works out
/// (#808): a test reading a file it just wrote.
#[cfg(test)]
pub(crate) fn wait_settled(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + SETTLE_WHOLE_SECONDS * 2;
    while !fs::metadata(path).is_ok_and(|m| settled(&m, SystemTime::now())) {
        assert!(
            std::time::Instant::now() < deadline,
            "{} never settled",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// How long after its last change a file read at `started` must have been left alone for
/// its mtime and ctime to tell its bytes apart. The kernel stamps files from a coarse
/// clock (one jiffy, up to 10 ms), so a write in the same tick as the last change keeps
/// both stamps; a whole-second stamp (no nanoseconds) gets a 2 s margin.
const SETTLE_FINE: std::time::Duration = std::time::Duration::from_millis(30);
const SETTLE_WHOLE_SECONDS: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether `meta` (read at `started`) was last changed long enough before it that a write
/// during the read could not have kept its timestamps (#629). A file changed just before,
/// or stamped in the future, is read but what is derived from it is not cached.
fn settled(meta: &fs::Metadata, started: SystemTime) -> bool {
    [
        (meta.mtime(), meta.mtime_nsec()),
        (meta.ctime(), meta.ctime_nsec()),
    ]
    .into_iter()
    .all(|(secs, nsec)| stamp_settled(secs, nsec, started))
}

/// A file stamped in the future (#913: clock skew, an extracted tarball) never settles by
/// [`settled`]. Its stamps count as settled once its size, mtime and ctime have stayed
/// the same for [`SETTLE_WHOLE_SECONDS`] by Petard's own clock, from the first read that
/// saw them, while every stamp not in the future is settled. Each read calls this, so
/// the first one only starts the wait.
fn future_stamps_settled(meta: &fs::Metadata, started: SystemTime) -> bool {
    if !only_future_unsettled(meta, started) {
        return false;
    }
    let seen_now = FutureStamps {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
    };
    let now = std::time::Instant::now();
    let mut seen = lock(&FUTURE_STAMPS);
    if let Some(i) = seen
        .iter()
        .position(|(s, _)| (s.dev, s.ino) == (seen_now.dev, seen_now.ino))
    {
        if seen[i].0 == seen_now {
            return now.duration_since(seen[i].1) >= SETTLE_WHOLE_SECONDS;
        }
        seen.remove(i);
    }
    while seen.len() >= MAX_FUTURE_STAMPS {
        seen.remove(0);
    }
    seen.push((seen_now, now));
    false
}

/// The identity of bytes read whole from a file that had not settled (#913).
#[derive(Debug, Clone)]
struct Unsettled {
    file: DwarfFileId,
    /// Only a stamp in the future kept the file from settling.
    only_future: bool,
    /// The read began at least a clock tick after every stamp not in the future, so no
    /// write after it could have kept them ([`read_past_tick`]).
    read_past_tick: bool,
}

/// Whether a read that began at `started` began a whole clock tick (10 ms; 2 s for a
/// whole-second stamp) after each stamp of `meta` that is not in the future: a write
/// after that read changes the stamps, so once they are seen settled with the same
/// identity, those bytes are the settled ones.
fn read_past_tick(meta: &fs::Metadata, started: SystemTime) -> bool {
    [
        (meta.mtime(), meta.mtime_nsec()),
        (meta.ctime(), meta.ctime_nsec()),
    ]
    .into_iter()
    .all(|(s, n)| {
        let tick = if n == 0 {
            SETTLE_WHOLE_SECONDS
        } else {
            std::time::Duration::from_millis(10)
        };
        stamp_time(s, n).is_some_and(|t| t > started || t + tick <= started)
    })
}

/// Whether `meta` (read at `started`) is unsettled only because a stamp is in the future:
/// every other stamp is settled.
fn only_future_unsettled(meta: &fs::Metadata, started: SystemTime) -> bool {
    let stamps = [
        (meta.mtime(), meta.mtime_nsec()),
        (meta.ctime(), meta.ctime_nsec()),
    ];
    stamps
        .iter()
        .any(|&(s, n)| stamp_time(s, n).is_some_and(|t| t > started))
        && stamps.iter().all(|&(s, n)| {
            stamp_settled(s, n, started) || stamp_time(s, n).is_some_and(|t| t > started)
        })
}

/// The stamps of a file stamped in the future, first seen at the paired instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FutureStamps {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

static FUTURE_STAMPS: Mutex<Vec<(FutureStamps, std::time::Instant)>> = Mutex::new(Vec::new());
/// Most files stamped in the future watched at once; the oldest goes first.
const MAX_FUTURE_STAMPS: usize = 64;

/// Which of `path`'s stamps (`mtime`, then `ctime`) is ahead of this host's clock, and
/// by how much, for `debug_info_status` (#913).
fn stamp_ahead(path: &str) -> Option<(&'static str, std::time::Duration)> {
    let meta = fs::metadata(path).ok()?;
    let now = SystemTime::now();
    [
        ("mtime", meta.mtime(), meta.mtime_nsec()),
        ("ctime", meta.ctime(), meta.ctime_nsec()),
    ]
    .into_iter()
    .find_map(|(which, s, n)| Some((which, stamp_time(s, n)?.duration_since(now).ok()?)))
}

/// A stamp (`secs`, `nsec`) as a time.
fn stamp_time(secs: i64, nsec: i64) -> Option<SystemTime> {
    let (s, n) = u64::try_from(secs).ok().zip(u32::try_from(nsec).ok())?;
    SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::new(s, n))
}

/// Whether one timestamp (`secs`, `nsec`) is far enough before `started`. Each stamp gets
/// its own margin, since a filesystem can keep them at different precisions (vfat: 2 s
/// mtime, 10 ms ctime).
fn stamp_settled(secs: i64, nsec: i64, started: SystemTime) -> bool {
    let margin = if nsec == 0 {
        SETTLE_WHOLE_SECONDS
    } else {
        SETTLE_FINE
    };
    u64::try_from(secs)
        .ok()
        .zip(u32::try_from(nsec).ok())
        .and_then(|(s, n)| SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::new(s, n)))
        .and_then(|t| t.checked_add(margin))
        .is_some_and(|t| t <= started)
}

/// The decompressed DWARF of `path`, or why there is none to read.
fn open_dwarf<'d>(
    path: &str,
    file: &object::File<'d>,
) -> Result<gimli::DwarfSections<Cow<'d, [u8]>>> {
    if file.section_by_name(".debug_info").is_none() {
        bail!("{path} has no DWARF: no .debug_info section");
    }
    dwarf_sections(file, None).with_context(|| format!("DWARF of {path} unreadable"))
}

/// The `.dwo` file named by the first split-DWARF skeleton unit (`DW_TAG_skeleton_unit`,
/// or a DWARF 4 unit with `DW_AT_GNU_dwo_name`), if any.
fn split_dwarf_name(dwarf: &gimli::Dwarf<Reader<'_>>) -> Option<String> {
    let mut units = dwarf.units();
    while let Ok(Some(header)) = units.next() {
        let skeleton = matches!(header.type_(), gimli::UnitType::Skeleton(_));
        let Ok(unit) = dwarf.unit(header) else {
            continue;
        };
        let name = unit
            .dwo_name()
            .ok()
            .flatten()
            .and_then(|v| dwarf.attr_string(&unit, v).ok())
            .map(|s| s.to_string_lossy().into_owned());
        if name.is_some() || skeleton || unit.dwo_id.is_some() {
            return Some(name.unwrap_or_else(|| "an unnamed .dwo".into()));
        }
    }
    None
}

fn join_dwarf_path(comp_dir: &str, dir: &str, name: &str) -> String {
    if name.starts_with('/') {
        return name.to_string();
    }
    let base = if dir.starts_with('/') || comp_dir.is_empty() {
        dir.to_string()
    } else if dir.is_empty() {
        comp_dir.to_string()
    } else {
        format!("{comp_dir}/{dir}")
    };
    if base.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", base.trim_end_matches('/'), name)
    }
}

/// File length and mtime: a cached parse is reused while both match.
type Stamp = (u64, Option<SystemTime>);

/// Parsed ELF files keyed by path, reused across stops and relaunches.
#[derive(Default)]
pub struct SymbolCache {
    /// A file that failed to parse keeps the error, so the main binary can report it.
    files: HashMap<String, (Stamp, std::result::Result<Arc<ElfInfo>, String>)>,
    perf_maps: HashMap<i32, PerfMapState>,
}

impl SymbolCache {
    fn load(&mut self, path: &str) -> std::result::Result<Arc<ElfInfo>, String> {
        let meta = fs::metadata(path).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("not a regular file".into());
        }
        if meta.len() > MAX_ELF_BYTES {
            return Err(format!("over the {MAX_ELF_BYTES}-byte limit for ELF files"));
        }
        let stamp: Stamp = (meta.len(), meta.modified().ok());
        if let Some((seen, info)) = self.files.get(path) {
            // A debug file put in place (or replaced) since is read on the next load.
            let debug_current = info.as_ref().map_or(true, |i| i.debug_still_current());
            if *seen == stamp && debug_current {
                return info.clone();
            }
        }
        let info = open_regular(path)
            .and_then(|(mut f, _)| {
                let mut data = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
                f.read_to_end(&mut data).map(|_| data)
            })
            .map_err(anyhow::Error::from)
            .and_then(|data| ElfInfo::parse_with_meta(path, &data, Some(&meta)))
            .map(Arc::new)
            .map_err(|e| {
                tracing::debug!("symbols: {path}: {e:#}");
                format!("{e:#}")
            });
        self.files.insert(path.to_string(), (stamp, info.clone()));
        info
    }

    /// Forgets what was read of `pid`'s perf map: the process is gone or the pid is new.
    pub fn forget_process(&mut self, pid: i32) {
        self.perf_maps.remove(&pid);
    }

    /// The perf map of `pid`, re-read when its size or mtime changed: from where the last
    /// read stopped when the file only grew, else from the start. The path is opened
    /// through `/proc/<via>/root` (`via`: a live thread of `pid`) so it is the target's
    /// `/tmp`, without following a final symlink and only as a regular file.
    ///
    /// Up to `PERF_MAP_INLINE_BYTES` of new bytes are parsed here; a larger backlog is
    /// parsed by a [`PerfMapReader`] thread, and until it is done the map holds what it
    /// has parsed so far.
    fn perf_map(&mut self, pid: i32, via: i32) -> Option<PerfMap> {
        let path = format!("/tmp/perf-{pid}.map");
        let opened = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(format!("/proc/{via}/root{path}"))
            .and_then(|f| Ok((f.metadata()?, f)));
        let (meta, mut file) = match opened {
            Ok((meta, file)) if meta.is_file() => (meta, file),
            _ => {
                self.perf_maps.remove(&pid);
                return None;
            }
        };
        let mut replaced = None;
        let mut state = match self.perf_maps.remove(&pid) {
            Some(PerfMapState::Reading(reader)) => match reader.at_stop(&mut file, &meta) {
                ReaderAtStop::Reading(reader) => {
                    let map = reader.snapshot(path, meta.len());
                    self.perf_maps.insert(pid, PerfMapState::Reading(reader));
                    return Some(map);
                }
                ReaderAtStop::Done(state) => state,
                ReaderAtStop::Rewritten(discarded) => {
                    replaced = discarded;
                    PerfMapFile::default()
                }
            },
            Some(PerfMapState::Read(state)) => state,
            None => PerfMapFile::default(),
        };
        let stamp: Stamp = (meta.len(), meta.modified().ok());
        // Set when this stop's read is unfinished, so a miss says names may be missing.
        let mut reading_to = None;
        if state.stamp != Some(stamp) {
            if !state.only_grew(&mut file, &meta, stamp) {
                let fresh = PerfMapFile {
                    ino: meta.ino(),
                    ..PerfMapFile::default()
                };
                let old = std::mem::replace(&mut state, fresh);
                replaced.get_or_insert(old);
                // Taken now, so a rewrite that lands while the file is read shows.
                state.still_holds_what_was_read(&mut file);
            }
            state.seen = Some(stamp);
            let goal = meta.len().min(MAX_PERF_MAP_BYTES);
            if goal.saturating_sub(state.read_to) > PERF_MAP_INLINE_BYTES {
                let reader = PerfMapReader::start(state, file, stamp, goal, replaced);
                let map = reader.snapshot(path, meta.len());
                self.perf_maps.insert(pid, PerfMapState::Reading(reader));
                return Some(map);
            }
            let progress = PerfMapProgress::default();
            if !state.read_up_to(&mut file, goal, stamp, &progress) {
                // Rewritten while it was read: read it again at the next stop. Until then
                // the map is empty but not known to lack a name.
                state = PerfMapFile::default();
                reading_to = Some(goal);
            }
            // Freeing a large earlier parse takes a while; do it off the stop path.
            if let Some(old) = replaced.filter(|old| old.read_to > PERF_MAP_INLINE_BYTES) {
                let free = std::thread::Builder::new().name("perf-map-free".into());
                let _ = free.spawn(move || drop(old));
            }
        }
        let map = PerfMap::new(path, state.read_to, &state.entries, meta.len(), reading_to);
        self.perf_maps.insert(pid, PerfMapState::Read(state));
        Some(map)
    }

    /// Resolver for process `pid` from its current memory regions, its `/proc` files read
    /// through `via`, a live thread of it.
    pub fn resolver(
        &mut self,
        pid: i32,
        via: i32,
        regions: &[MemRegion],
        main_binary: Option<&str>,
    ) -> Resolver {
        let main = main_binary.and_then(|b| fs::canonicalize(b).ok());
        // The kernel's own name for the main executable, as the maps lines write it,
        // ` (deleted)` included (#744); the binary Petard started or attached to when
        // that link cannot be read.
        let exe = fs::read_link(format!("/proc/{via}/exe"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        // A maps line of the main executable whose file is gone from its path: replaced
        // (`mv` over it) or unlinked since the target loaded it, so the kernel appends
        // ` (deleted)`. A file whose own name ends that way is no deleted one: it is
        // told apart by the file at the path, whole, being the very file the line maps
        // (#744), compared as the #741 identity check compares (a mapping of it in
        // Petard's own process, so overlayfs device numbers read as in maps). Only main
        // executable paths ending ` (deleted)` are checked, once each.
        let names_main = |path: &str, on_disk: &str| {
            exe.as_deref() == Some(path)
                || main_binary.is_some_and(|b| b == path || b == on_disk)
                || main.as_deref() == Some(Path::new(on_disk))
        };
        let main_deleted = |r: &MemRegion| {
            r.path.strip_suffix(" (deleted)").is_some_and(|on_disk| {
                names_main(&r.path, on_disk)
                    && !crate::debug::is_mapped_file(&r.path, &r.dev, r.inode)
            })
        };
        let mut modules: Vec<Module> = Vec::new();
        let mut main_missing = None;
        let mut deleted_main: Option<&str> = None;
        let mut unloadable: Vec<(String, String)> = Vec::new();
        for r in regions {
            if !r.path.starts_with('/') || deleted_main == Some(r.path.as_str()) {
                continue;
            }
            if let Some(m) = modules.iter_mut().find(|m| m.info.path == r.path) {
                m.start = m.start.min(r.start);
                m.end = m.end.max(r.end);
                if m.bias.is_none() {
                    m.bias = m.info.bias_for(r.start, r.offset);
                }
                continue;
            }
            if deleted_main.is_none() && main_deleted(r) {
                deleted_main = Some(&r.path);
                let on_disk = r.path.trim_end_matches(" (deleted)");
                main_missing = Some(if on_disk.starts_with("/memfd:") {
                    format!(
                        "the main binary is a memfd (its maps lines name `{}`): a memfd or \
                         fexecve'd binary has no file on disk, so its symbols, DWARF and \
                         vtables are not read",
                        r.path
                    )
                } else {
                    format!(
                        "the main binary {on_disk} was replaced or deleted on disk after the \
                         target loaded it (its maps lines name `{}`), so its symbols, DWARF \
                         and vtables are not read; relaunch the target to debug the file \
                         now on disk",
                        r.path
                    )
                });
                unloadable.push((
                    r.path.clone(),
                    "the file was replaced or deleted on disk".into(),
                ));
                continue;
            }
            let is_main = match &exe {
                Some(exe) => *exe == r.path,
                None => main.as_deref().is_some_and(|p| Path::new(&r.path) == p),
            };
            let info = match self.load(&r.path) {
                Ok(info) => info,
                Err(e) => {
                    if is_main {
                        main_missing = Some(format!(
                            "{}: unreadable ELF, so it has no symbols or lines: {e}",
                            r.path
                        ));
                    }
                    if !unloadable.iter().any(|(path, _)| *path == r.path) {
                        unloadable.push((r.path.clone(), e));
                    }
                    continue;
                }
            };
            modules.push(Module {
                bias: info.bias_for(r.start, r.offset),
                info,
                start: r.start,
                end: r.end,
                is_main,
            });
        }
        extend_to_image_end(&mut modules);
        // Main program first so bare names resolve there before libc.
        modules.sort_by_key(|m| !m.is_main);
        let executable = regions
            .iter()
            .filter(|r| r.perms.as_bytes().get(2) == Some(&b'x'))
            .map(|r| (r.start, r.end))
            .collect();
        Resolver {
            modules,
            main_missing,
            unloadable,
            perf_map: self.perf_map(pid, via),
            executable: Some(executable),
        }
    }
}

/// Bytes from the start of a perf map kept to tell an append from a rewrite.
const PERF_MAP_PREFIX: usize = 256;
/// Bytes before the read position kept for the same check: a rewrite that keeps the
/// first bytes (`O_TRUNC`, then the same leading entries) differs in the lines it ends on.
const PERF_MAP_TAIL: usize = 4096;

/// Read position in one target's perf map file.
#[derive(Default)]
struct PerfMapFile {
    ino: u64,
    /// Size and mtime when the file was last read in full; `None` while more is to read.
    stamp: Option<Stamp>,
    /// Size and mtime at the last read, kept while `stamp` is cleared.
    seen: Option<Stamp>,
    read_to: u64,
    /// The first `PERF_MAP_PREFIX` bytes, taken before the first of them is parsed.
    prefix: Vec<u8>,
    /// The last `PERF_MAP_TAIL` bytes before `read_to`.
    tail: Vec<u8>,
    /// Shared with resolvers and a background read, which adds to it as it parses.
    entries: Arc<SharedPerfEntries>,
}

impl PerfMapFile {
    /// Whether the file is the one read so far with bytes appended: same inode, still
    /// as long, and the same first bytes and last bytes before where the last read
    /// stopped. A rewrite in place (`O_TRUNC`, then write) fails one of these unless it
    /// rewrote both ends byte for byte. Comparing the last bytes rather than looking for a
    /// newline also accepts a read that stopped at the size cap inside a line.
    /// A new mtime at the same or a smaller size is a rewrite too, whatever bytes it kept.
    fn only_grew(&mut self, file: &mut fs::File, meta: &fs::Metadata, stamp: Stamp) -> bool {
        if meta.ino() != self.ino || meta.len() < self.read_to {
            return false;
        }
        if let Some((len, mtime)) = self.seen {
            if stamp.0 < len || (stamp.0 == len && stamp.1 != mtime) {
                return false;
            }
        }
        self.still_holds_what_was_read(file)
    }

    /// Whether `file` still starts with `prefix` and holds `tail` just before `read_to`,
    /// so the bytes parsed so far are still its bytes. A `prefix` shorter than
    /// `PERF_MAP_PREFIX` is extended from the file once it matches.
    fn still_holds_what_was_read(&mut self, file: &mut fs::File) -> bool {
        let tail_at = self.read_to - self.tail.len() as u64;
        if read_at(file, tail_at, self.tail.len() as u64).as_deref() != Some(&self.tail[..]) {
            return false;
        }
        if self.prefix.len() == PERF_MAP_PREFIX {
            return read_at(file, 0, PERF_MAP_PREFIX as u64).as_deref() == Some(&self.prefix[..]);
        }
        match read_at(file, 0, PERF_MAP_PREFIX as u64) {
            Some(head) if head.starts_with(&self.prefix) => {
                self.prefix = head;
                true
            }
            _ => false,
        }
    }

    /// Records `consumed`, the bytes just parsed from `read_to` on.
    fn advance(&mut self, consumed: &[u8]) {
        self.read_to += consumed.len() as u64;
        self.tail.extend_from_slice(consumed);
        let excess = self.tail.len().saturating_sub(PERF_MAP_TAIL);
        self.tail.drain(..excess);
    }

    /// Parses `file` (as of `stamp`) from `read_to` up to `goal`, `MAX_PERF_MAP_READ` at a
    /// time, until `progress` says stop. Before and after each read the bytes parsed so
    /// far are checked against the file; `false` when they no longer match (the file was
    /// rewritten while it was read), and what was parsed must be dropped. The stamp is
    /// kept only when the read caught up, so a stop resumes an unfinished one.
    fn read_up_to(
        &mut self,
        file: &mut fs::File,
        goal: u64,
        stamp: Stamp,
        progress: &PerfMapProgress,
    ) -> bool {
        self.stamp = None;
        loop {
            if progress.stop.load(Ordering::Relaxed) {
                return true;
            }
            if !self.still_holds_what_was_read(file) {
                return false;
            }
            let from = self.read_to;
            let want = goal.saturating_sub(from).min(MAX_PERF_MAP_READ);
            match self.read_once(file, want, progress) {
                Some(true) => {}
                Some(false) => return true,
                None => return false,
            }
            #[cfg(test)]
            if let Some(hook) = tests::AFTER_PERF_MAP_READ.take() {
                hook();
            }
            if want < MAX_PERF_MAP_READ {
                // Caught up; a partial last line waits for the next change.
                if !self.still_holds_what_was_read(file) {
                    return false;
                }
                self.stamp = Some(stamp);
                return true;
            }
            if self.read_to == from {
                return true;
            }
        }
    }

    /// Reads and parses up to `want` bytes from `read_to`, through the last complete line:
    /// `Some(true)` when done, `Some(false)` when `progress` said stop part way, `None`
    /// when the first bytes read changed meanwhile (a rewrite, never an append).
    fn read_once(
        &mut self,
        file: &mut fs::File,
        want: u64,
        progress: &PerfMapProgress,
    ) -> Option<bool> {
        let tail = read_at(file, self.read_to, want).unwrap_or_default();
        // A partial last line waits for its newline, unless a full read has none.
        let complete = match tail.iter().rposition(|&b| b == b'\n') {
            Some(i) => i + 1,
            None if tail.len() as u64 == MAX_PERF_MAP_READ => tail.len(),
            None => 0,
        };
        if complete == 0 {
            return Some(true);
        }
        let head = &tail[..complete.min(PERF_MAP_TAIL)];
        if read_at(file, self.read_to, head.len() as u64).as_deref() != Some(head) {
            return None;
        }
        if !self
            .entries
            .add_lines(&tail[..complete], self.read_to, progress)
        {
            return Some(false);
        }
        self.advance(&tail[..complete]);
        Some(true)
    }
}

/// Unread perf map bytes a stop parses itself. A larger backlog (a big map read for the
/// first time or after a rewrite) goes to a [`PerfMapReader`], off the stop path.
const PERF_MAP_INLINE_BYTES: u64 = 256 * 1024;
/// Perf map lines parsed and added per lock of the entries: a lookup waits for one batch
/// at most, and a stopped read ends within one.
const PERF_MAP_INSERT_BATCH: usize = 1024;

/// One target's perf map: read up to some point, or being read in the background.
enum PerfMapState {
    Read(PerfMapFile),
    Reading(PerfMapReader),
}

/// How far a read has got, and whether it should stop.
#[derive(Default)]
struct PerfMapProgress {
    /// File offset parsed up to, batch by batch.
    read_to: AtomicU64,
    stop: AtomicBool,
}

/// A thread parsing a perf map backlog into the shared entries, which lookups use as
/// they fill; when done it returns the read position to [`SymbolCache::perf_map`].
struct PerfMapReader {
    ino: u64,
    /// Size and mtime when the read started.
    started: Stamp,
    /// The file's first bytes when the read started.
    prefix: Vec<u8>,
    /// File offset the reader stops at.
    goal: u64,
    entries: Arc<SharedPerfEntries>,
    progress: Arc<PerfMapProgress>,
    /// The read state, or `None` when the file was rewritten while it was read.
    thread: Option<std::thread::JoinHandle<Option<PerfMapFile>>>,
}

/// What became of a [`PerfMapReader`] at a stop.
enum ReaderAtStop {
    Reading(PerfMapReader),
    Done(PerfMapFile),
    /// The file was replaced or rewritten: read it again from the start. Holds the
    /// discarded parse when the reader had finished, to drop off the stop path.
    Rewritten(Option<PerfMapFile>),
}

impl PerfMapReader {
    /// Starts parsing `file` (as of `stamp`) from `state.read_to` up to `goal`, after
    /// dropping `replaced` (an earlier parse of the file, maybe large) on that thread too.
    /// Should the thread fail to start, the reader finishes at once, with nothing read.
    fn start(
        mut state: PerfMapFile,
        mut file: fs::File,
        stamp: Stamp,
        goal: u64,
        replaced: Option<PerfMapFile>,
    ) -> Self {
        let progress = Arc::new(PerfMapProgress {
            read_to: AtomicU64::new(state.read_to),
            stop: AtomicBool::new(false),
        });
        let (ino, prefix, entries) = (state.ino, state.prefix.clone(), state.entries.clone());
        let shared = progress.clone();
        let thread = std::thread::Builder::new()
            .name("perf-map-reader".into())
            .spawn(move || {
                drop(replaced);
                let intact = state.read_up_to(&mut file, goal, stamp, &shared);
                intact.then_some(state)
            })
            .inspect_err(|e| tracing::warn!("symbols: perf map reader: {e}"))
            .ok();
        Self {
            ino,
            started: stamp,
            prefix,
            goal,
            entries,
            progress,
            thread,
        }
    }

    /// The reader at a stop that found `file` (`meta`): still reading, done, or reading
    /// a file that was since replaced or rewritten (another inode, shorter, a new mtime at
    /// the same size, or other first bytes). A dropped reader stops within one batch.
    fn at_stop(mut self, file: &mut fs::File, meta: &fs::Metadata) -> ReaderAtStop {
        let (len, mtime) = self.started;
        let rewritten = meta.ino() != self.ino
            || meta.len() < len
            || (meta.len() == len && meta.modified().ok() != mtime)
            || read_at(file, 0, self.prefix.len() as u64).as_deref() != Some(&self.prefix[..]);
        let finished = match self.thread.take() {
            Some(thread) if !thread.is_finished() => {
                if !rewritten {
                    self.thread = Some(thread);
                    return ReaderAtStop::Reading(self);
                }
                return ReaderAtStop::Rewritten(None);
            }
            Some(thread) => thread.join().ok().flatten(),
            None => None,
        };
        match finished {
            Some(state) if !rewritten => ReaderAtStop::Done(state),
            discarded => ReaderAtStop::Rewritten(discarded),
        }
    }

    /// The map as parsed so far.
    fn snapshot(&self, path: String, len: u64) -> PerfMap {
        let read_to = self.progress.read_to.load(Ordering::Relaxed);
        PerfMap::new(path, read_to, &self.entries, len, Some(self.goal))
    }
}

impl Drop for PerfMapReader {
    fn drop(&mut self) {
        self.progress.stop.store(true, Ordering::Relaxed);
    }
}

/// `m` locked, also after a panic elsewhere: entries are added whole, never torn.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// No read is adding perf map lines.
const ADDING_NONE: u8 = 0;
/// A read is adding lines.
const ADDING: u8 = 1;
/// A read is adding lines and a lookup just held the lock: the read's batch goes next.
const ADDING_DUE: u8 = 2;

/// Perf map entries shared by lookups and a background read. The read parses and adds
/// lines `PERF_MAP_INSERT_BATCH` per lock; lookups and batches take turns when both
/// want the lock, so neither waits long for the other.
#[derive(Default)]
struct SharedPerfEntries {
    entries: Mutex<PerfMapEntries>,
    /// Lookups waiting for `entries`.
    waiting: AtomicUsize,
    /// `ADDING_NONE`, `ADDING` or `ADDING_DUE`.
    adding: AtomicU8,
}

/// A lookup's hold on [`SharedPerfEntries`]; releasing it gives a running read its turn.
struct PerfEntriesGuard<'a> {
    entries: std::sync::MutexGuard<'a, PerfMapEntries>,
    shared: &'a SharedPerfEntries,
}

impl std::ops::Deref for PerfEntriesGuard<'_> {
    type Target = PerfMapEntries;

    fn deref(&self) -> &PerfMapEntries {
        &self.entries
    }
}

impl Drop for PerfEntriesGuard<'_> {
    fn drop(&mut self) {
        let _ = self.shared.adding.compare_exchange(
            ADDING,
            ADDING_DUE,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
}

impl SharedPerfEntries {
    fn lock(&self) -> PerfEntriesGuard<'_> {
        while self.adding.load(Ordering::SeqCst) == ADDING_DUE {
            std::thread::yield_now();
        }
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let entries = lock(&self.entries);
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        PerfEntriesGuard {
            entries,
            shared: self,
        }
    }

    /// Parses perf map `text` (from file offset `from`) and adds its lines, a batch at a
    /// time, recording each batch in `progress`; parsing holds no lock. `false` when
    /// `progress` said stop before the end.
    fn add_lines(&self, text: &[u8], from: u64, progress: &PerfMapProgress) -> bool {
        self.adding.store(ADDING, Ordering::SeqCst);
        let _adding = AddingLines(&self.adding);
        let mut lines = text.split(|&b| b == b'\n');
        let mut parsed_to = 0;
        let finished = loop {
            let mut batch = Vec::with_capacity(PERF_MAP_INSERT_BATCH);
            while batch.len() < PERF_MAP_INSERT_BATCH {
                let Some(line) = lines.next() else { break };
                parsed_to = (parsed_to + line.len() + 1).min(text.len());
                batch.extend(parse_perf_map_line(line));
            }
            if batch.is_empty() {
                break true;
            }
            if progress.stop.load(Ordering::Relaxed) {
                break false;
            }
            while self.waiting.load(Ordering::SeqCst) > 0
                && self.adding.load(Ordering::SeqCst) != ADDING_DUE
            {
                std::thread::yield_now();
            }
            let mut entries = lock(&self.entries);
            for (start, end, name) in batch {
                entries.insert(start, end, name);
            }
            #[cfg(test)]
            if tests::PANIC_IN_PERF_MAP_BATCH.get() {
                panic!("injected perf map reader panic");
            }
            drop(entries);
            self.adding.store(ADDING, Ordering::SeqCst);
            progress
                .read_to
                .store(from + parsed_to as u64, Ordering::Relaxed);
        };
        finished
    }
}

/// Sets `adding` back to `ADDING_NONE` when a read stops adding lines, also when it
/// unwinds from a panic, so lookups never wait for a turn the read will not take.
struct AddingLines<'a>(&'a AtomicU8);

impl Drop for AddingLines<'_> {
    fn drop(&mut self) {
        self.0.store(ADDING_NONE, Ordering::SeqCst);
    }
}

/// Up to `len` bytes of `file` from `offset`.
fn read_at(file: &mut fs::File, offset: u64, len: u64) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = Vec::new();
    file.take(len).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// A perf map as of one resolver.
struct PerfMap {
    path: String,
    bytes: u64,
    truncated: bool,
    entries: Arc<SharedPerfEntries>,
    /// While the file is not read in full (a background read is parsing it, or a read at
    /// the stop found it rewritten and the next stop reads it again): the offset to read to.
    reading_to: Option<u64>,
}

impl PerfMap {
    /// The map at `path` (`len` bytes long) parsed up to `bytes`.
    fn new(
        path: String,
        bytes: u64,
        entries: &Arc<SharedPerfEntries>,
        len: u64,
        reading_to: Option<u64>,
    ) -> Self {
        Self {
            path,
            bytes,
            truncated: entries.lock().truncated || len > MAX_PERF_MAP_BYTES,
            entries: entries.clone(),
            reading_to,
        }
    }

    fn entries(&self) -> PerfEntriesGuard<'_> {
        self.entries.lock()
    }

    /// `/tmp/perf-7.map is still being read: 8388608 of 67108864 bytes parsed, ...` while
    /// the file is not read in full.
    fn reading_note(&self) -> Option<String> {
        let goal = self.reading_to?;
        Some(format!(
            "{} is still being read: {} of {goal} bytes parsed, so names may be missing; \
             retry shortly",
            self.path, self.bytes
        ))
    }
}

/// One perf map range; `seq` orders entries by when they were added.
#[derive(Debug, Clone)]
struct PerfEntry {
    end: u64,
    name: String,
    seq: u64,
}

/// JIT code ranges from perf map lines `START SIZE name` (hex, perf's `jit-interface.txt`).
/// Ranges never overlap: a later line replaces every earlier one it overlaps, as JITs
/// reuse addresses.
#[derive(Debug, Default, Clone)]
struct PerfMapEntries {
    by_start: BTreeMap<u64, PerfEntry>,
    added: u64,
    /// An entry was dropped at `MAX_PERF_MAP_ENTRIES`.
    truncated: bool,
}

impl PerfMapEntries {
    fn insert(&mut self, start: u64, end: u64, name: String) {
        let overlapped: Vec<u64> = self
            .by_start
            .range(..end)
            .rev()
            .take_while(|(_, e)| e.end > start)
            .map(|(&s, _)| s)
            .collect();
        for s in overlapped {
            self.by_start.remove(&s);
        }
        if self.by_start.len() >= MAX_PERF_MAP_ENTRIES {
            self.truncated = true;
            return;
        }
        self.added += 1;
        let seq = self.added;
        self.by_start.insert(start, PerfEntry { end, name, seq });
    }

    /// Start, end and name of the range covering `addr`.
    fn at(&self, addr: u64) -> Option<(u64, u64, &str)> {
        let (&start, e) = self.by_start.range(..=addr).next_back()?;
        (addr < e.end).then_some((start, e.end, e.name.as_str()))
    }

    /// Start of the most recently added entry named `name`.
    fn start_of(&self, name: &str) -> Option<u64> {
        self.by_start
            .iter()
            .filter(|(_, e)| e.name == name)
            .max_by_key(|(_, e)| e.seq)
            .map(|(&s, _)| s)
    }
}

/// Unicode format characters (category Cf: bidi overrides, zero-width marks) that would
/// let a target-written name display as something else.
fn is_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0xad | 0x600..=0x605
            | 0x61c
            | 0x6dd
            | 0x70f
            | 0x890..=0x891
            | 0x8e2
            | 0x180e
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x110bd
            | 0x110cd
            | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3
            | 0x1d173..=0x1d17a
            | 0xe0001
            | 0xe0020..=0xe007f
    )
}

/// `7f00a000 2a jit_answer` -> `(start, end, name)`; `None` for a malformed line. In the
/// name, control characters become `?`, format characters are dropped, and it is cut to
/// `MAX_PERF_NAME_CHARS`.
fn parse_perf_map_line(line: &[u8]) -> Option<(u64, u64, String)> {
    let line = String::from_utf8_lossy(line);
    let (start, rest) = line.trim().split_once(' ')?;
    let (size, name) = rest.trim_start().split_once(' ')?;
    let hex = |s: &str| {
        let digits = s.strip_prefix("0x").unwrap_or(s);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u64::from_str_radix(digits, 16).ok()
    };
    let start = hex(start)?;
    let end = start.checked_add(hex(size)?)?;
    if end == start {
        return None;
    }
    let name: String = name
        .chars()
        .filter(|&c| !is_format_char(c))
        .take(MAX_PERF_NAME_CHARS)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    let name = name.trim();
    (!name.is_empty()).then(|| (start, end, name.to_string()))
}

/// Grow each module over its anonymous `.bss` tail, up to its last PT_LOAD's `memsz`
/// and never into the next module.
fn extend_to_image_end(modules: &mut [Module]) {
    let mut starts: Vec<u64> = modules.iter().map(|m| m.start).collect();
    starts.sort_unstable();
    for m in modules.iter_mut() {
        let Some(bias) = m.bias else { continue };
        let next_start = starts
            .iter()
            .copied()
            .find(|&s| s > m.start)
            .unwrap_or(u64::MAX);
        let image_end = bias.wrapping_add(m.info.image_end).min(next_start);
        m.end = m.end.max(image_end);
    }
}

#[derive(Clone)]
struct Module {
    info: Arc<ElfInfo>,
    bias: Option<u64>,
    start: u64,
    end: u64,
    is_main: bool,
}

impl Module {
    fn bias(&self) -> u64 {
        self.bias.unwrap_or(0)
    }
}

/// A runtime address described for people and models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub addr: u64,
    pub symbol: Option<String>,
    pub offset: u64,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub module: String,
    /// The raw ELF name when `symbol` is demangled.
    pub mangled: Option<String>,
}

impl Location {
    /// `array_extend_impl+0x55 (py/objarray.c:130)`, or the module and offset. Names from
    /// the target-written perf map end in ` [perf-map]`.
    pub fn label(&self) -> String {
        let mut s = self
            .symbol_offset()
            .unwrap_or_else(|| format!("{}+0x{:x}", basename(&self.module), self.offset));
        if let (Some(file), Some(line)) = (&self.file, self.line) {
            s.push_str(&format!(" ({}:{line})", short_path(file)));
        }
        s.push_str(self.origin_marker());
        s
    }

    /// `symbol` or `symbol+0x10`; `None` without a symbol.
    pub fn symbol_offset(&self) -> Option<String> {
        let sym = self.symbol.as_ref()?;
        Some(match self.offset {
            0 => sym.clone(),
            off => format!("{sym}+0x{off:x}"),
        })
    }

    /// ` [perf-map]` when the name comes from the target-written perf map, else empty.
    pub fn origin_marker(&self) -> &'static str {
        if self.module == PERF_MAP_MODULE {
            " [perf-map]"
        } else {
            ""
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "addr": self.addr,
            "addr_hex": format!("0x{:x}", self.addr),
            "label": self.label(),
            "symbol": self.symbol,
            "offset": self.offset,
            "file": self.file,
            "line": self.line,
            "module": self.module,
        });
        if let Some(mangled) = &self.mangled {
            v["mangled"] = json!(mangled);
        }
        v
    }
}

/// Most items an error lists before summing up the rest as `and N more`.
const MAX_LISTED: usize = 8;

/// `items` joined by `sep`, the first `MAX_LISTED` of them, then `and N more`.
fn capped_list<S: AsRef<str>>(items: &[S], sep: &str) -> String {
    let mut out: Vec<&str> = items.iter().take(MAX_LISTED).map(AsRef::as_ref).collect();
    let more = items.len().saturating_sub(MAX_LISTED);
    let more_text = format!("and {more} more");
    if more > 0 {
        out.push(&more_text);
    }
    out.join(sep)
}

/// Whether source path `path` is `wanted` or ends with `/wanted`.
fn path_matches(path: &str, wanted: &str) -> bool {
    let wanted = wanted.trim_start_matches("./");
    path == wanted || path.ends_with(&format!("/{wanted}"))
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Last three path components: enough to tell `py/objarray.c` apart.
/// The last three components of a source path, e.g. `projects/p1/fixture.c`.
pub(crate) fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let keep = parts.len().saturating_sub(3);
    parts[keep..].join("/")
}

/// `.eh_frame` rule for one pc: CFA = `cfa_reg` + `cfa_offset`, return address and
/// saved rbp at CFA-relative offsets, and how each callee-saved register
/// ([`CALLEE_SAVED`] order) is recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRule {
    pub cfa_reg: CfaReg,
    pub cfa_offset: i64,
    pub ra_offset: Option<i64>,
    pub rbp_offset: Option<i64>,
    pub saved: [SavedRule; 6],
    /// The size of a stack word, of the return address and of each saved register: 4 in
    /// an ELF32 module, 8 otherwise (#899).
    pub word: u64,
    /// An ELF32 module's rules for esi and edi, callee-saved in the i386 ABI (their
    /// x86-64 counterparts rsi and rdi are not); `None` in an ELF64 module.
    pub esi_edi: Option<[SavedRule; 2]>,
}

/// Registers the x86-64 SysV ABI makes a callee preserve, in [`FrameRule::saved`] order.
pub const CALLEE_SAVED: [&str; 6] = ["rbx", "rbp", "r12", "r13", "r14", "r15"];

/// How the caller's value of one callee-saved register is recovered at a pc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedRule {
    /// No rule or `same_value`: the function has not changed it yet.
    Unchanged,
    /// Saved in memory at CFA + offset.
    At(i64),
    /// The caller's value is CFA + offset.
    CfaPlus(i64),
    /// Held in another register (DWARF number).
    InRegister(u16),
    /// `undefined`, a DWARF expression or another rule this unwinder does not evaluate.
    Unknown(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CfaReg {
    Rsp,
    Rbp,
}

pub struct Resolver {
    modules: Vec<Module>,
    /// Why the main executable has no module: its ELF could not be parsed, or the file
    /// was replaced or deleted on disk since the target loaded it (#744).
    main_missing: Option<String>,
    /// Mapped files whose ELF could not be loaded: (path, why).
    unloadable: Vec<(String, String)>,
    perf_map: Option<PerfMap>,
    /// The target's executable mappings `[start, end)` when the resolver was built from
    /// them; `None` for one built otherwise (#902).
    executable: Option<Vec<(u64, u64)>>,
}

impl Resolver {
    /// Whether `addr` is in an executable mapping; `None` when the mappings are unknown.
    pub fn executable(&self, addr: u64) -> Option<bool> {
        self.executable
            .as_ref()
            .map(|r| r.iter().any(|&(start, end)| addr >= start && addr < end))
    }

    /// The run-time address of `name`, a file-local data symbol of the loaded module
    /// whose file name is `module`, from that module's debug file (#846: glibc's
    /// `main_arena`, which only libc6-dbg's `.symtab` names). Never part of name lookup.
    pub fn debug_local_data(&self, module: &str, name: &str) -> Option<u64> {
        self.modules
            .iter()
            .filter(|m| basename(&m.info.path) == module)
            .find_map(|m| {
                m.info
                    .debug_data
                    .iter()
                    .find(|s| s.name == name)
                    .map(|s| s.addr.wrapping_add(m.bias()))
            })
    }

    fn module_at(&self, addr: u64) -> Option<&Module> {
        self.modules
            .iter()
            .find(|m| addr >= m.start && addr < m.end)
    }

    /// Perf map range covering `addr` outside every module: start, end and name.
    fn perf_map_at(&self, addr: u64) -> Option<(u64, String)> {
        if self.module_at(addr).is_some() {
            return None;
        }
        let entries = self.perf_map.as_ref()?.entries();
        entries
            .at(addr)
            .map(|(start, _, name)| (start, name.to_string()))
    }

    /// Runtime address → symbol, offset and source line.
    pub fn locate(&self, addr: u64) -> Option<Location> {
        self.locate_with(addr, true)
    }

    /// The module holding `addr` alone, as a resolver of its own (#892): kept with a
    /// fault recorded before that module's line table was read, it labels the fault
    /// later whichever target is active then, and after the fault's own is gone.
    pub fn for_addr(&self, addr: u64) -> Option<Resolver> {
        Some(Resolver {
            modules: vec![self.module_at(addr)?.clone()],
            main_missing: None,
            unloadable: Vec::new(),
            perf_map: None,
            executable: None,
        })
    }

    /// The line table of the module holding `addr` is read (or `addr` is in no module):
    /// [`Self::label_now`] has the line [`Self::label`] would have. False while a
    /// worker thread is still reading a separate debug file's table (#892).
    pub fn lines_ready(&self, addr: u64) -> bool {
        self.module_at(addr)
            .is_none_or(|m| m.info.line_table.get().is_some())
    }

    /// [`Self::label`] for a stop report (#892): the source line only when the module's
    /// line table is at hand. A separate debug file's that is not read yet is read on a
    /// worker thread, for the next stop, `backtrace` or `file:line`, while this label has
    /// the symbol and offset only.
    pub fn label_now(&self, addr: u64) -> Option<String> {
        self.locate_with(addr, false).map(|l| l.label())
    }

    /// [`Self::locate`]; without `wait_for_lines`, as [`Self::label_now`] reads lines.
    fn locate_with(&self, addr: u64, wait_for_lines: bool) -> Option<Location> {
        let Some(m) = self.module_at(addr) else {
            let (start, name) = self.perf_map_at(addr)?;
            return Some(Location {
                addr,
                symbol: Some(name),
                offset: addr - start,
                file: None,
                line: None,
                module: PERF_MAP_MODULE.to_string(),
                mangled: None,
            });
        };
        let rel = addr.wrapping_sub(m.bias());
        let (symbol, mangled, offset) = match m.info.symbol_at(rel) {
            Some((s, off)) => (Some(s.name.clone()), s.mangled.clone(), off),
            None => (None, None, addr - m.start),
        };
        let table = match wait_for_lines {
            true => Some(m.info.line_table()),
            false => m.info.line_table_now(),
        };
        let (file, line) = match table.and_then(|t| line_in(t, rel)) {
            Some((f, l)) => (Some(f.to_string()), Some(l)),
            None => (None, None),
        };
        Some(Location {
            addr,
            symbol,
            offset,
            file,
            line,
            module: m.info.path.clone(),
            mangled,
        })
    }

    /// ELF section (`.text`, `.rodata`, `.data`, `.bss`, ...) covering runtime `addr`.
    pub fn section_at(&self, addr: u64) -> Option<String> {
        let m = self.module_at(addr)?;
        m.info
            .section_at(addr.wrapping_sub(m.bias()))
            .map(str::to_string)
    }

    /// Sized data (non-function) symbols overlapping runtime `[start, end)` of one module,
    /// at most `cap` distinct names, in address order (#502: which globals a written page
    /// holds).
    pub fn data_symbols_in(&self, start: u64, end: u64, cap: usize) -> Vec<String> {
        let Some(m) = self.module_at(start) else {
            return Vec::new();
        };
        let (lo, hi) = (start.wrapping_sub(m.bias()), end.wrapping_sub(m.bias()));
        // Symbols starting a little before `lo` (a large array) may still cover it.
        let from = m
            .info
            .syms
            .partition_point(|s| s.addr < lo)
            .saturating_sub(8);
        let mut out: Vec<String> = Vec::new();
        for s in &m.info.syms[from..] {
            if s.addr >= hi || out.len() >= cap {
                break;
            }
            if s.func || s.size == 0 || s.addr + s.size <= lo || out.contains(&s.name) {
                continue;
            }
            out.push(s.name.clone());
        }
        out
    }

    /// Loaded sections overlapping runtime `[start, end)` of one module, in address order
    /// (#502).
    pub fn sections_in(&self, start: u64, end: u64) -> Vec<String> {
        let Some(m) = self.module_at(start) else {
            return Vec::new();
        };
        let (lo, hi) = (start.wrapping_sub(m.bias()), end.wrapping_sub(m.bias()));
        m.info
            .sections
            .iter()
            .filter(|(s, size, _)| *s < hi && s + size > lo)
            .map(|(_, _, name)| name.clone())
            .collect()
    }

    /// Runtime start and size of the sized function symbol covering `addr`.
    pub fn function_bounds(&self, addr: u64) -> Option<(u64, u64)> {
        let m = self.module_at(addr)?;
        let (sym, offset) = m.info.symbol_at(addr.wrapping_sub(m.bias()))?;
        (sym.func && sym.size > 0).then(|| (addr - offset, sym.size))
    }

    /// Highest runtime address at or below `addr` known to start an instruction (a
    /// function symbol or a DWARF line-table row of its module).
    pub fn known_insn_start_at_or_before(&self, addr: u64) -> Option<u64> {
        let m = self.module_at(addr)?;
        let rel = m
            .info
            .known_insn_start_at_or_before(addr.wrapping_sub(m.bias()))?;
        Some(rel.wrapping_add(m.bias()))
    }

    /// Location of backtrace frame `depth` at `pc`. A caller frame's pc is a return
    /// address, past the call: after a call to a noreturn function it is already the next
    /// function (or no symbol), and its line can be the next statement. So symbol, file and
    /// line come from the call itself (pc - 1), and the offset is that of pc.
    ///
    /// A frame interrupted by a signal holds the faulting pc, not a return address, and
    /// must not get pc - 1 if the unwinder ever produces one.
    pub fn locate_frame(&self, pc: u64, depth: usize) -> Option<Location> {
        if depth > 0 {
            if let Some(call) = self.locate(pc.saturating_sub(1)) {
                return Some(Location {
                    addr: pc,
                    offset: call.offset + 1,
                    ..call
                });
            }
        }
        self.locate(pc)
    }

    /// Label for `addr`, or `None` outside every mapped file.
    pub fn label(&self, addr: u64) -> Option<String> {
        self.locate(addr).map(|l| l.label())
    }

    /// Address expression → runtime address.
    ///
    /// Accepts a JSON integer, or a string: decimal, `0x` hex, `symbol`, `symbol+off`,
    /// `symbol-off`, `module!symbol`, or `file:line`. A C++ symbol is its full signature,
    /// its mangled name, or its name without parameters when that is not overloaded.
    pub fn resolve(&self, v: &Value) -> Result<u64> {
        if let Some(n) = v.as_u64() {
            return Ok(n);
        }
        let s = v
            .as_str()
            .ok_or_else(|| anyhow!("address must be an integer or a string"))?;
        self.resolve_str(s)
    }

    /// Whether any loaded module defines the symbol `name` (exact match).
    pub fn has_symbol(&self, name: &str) -> bool {
        self.modules
            .iter()
            .any(|m| m.info.by_name.contains_key(name))
    }

    /// Every definition of the symbol `name` (exact match) in the loaded modules, as
    /// `(module path, runtime address)`, one per distinct address (#741).
    pub fn definitions(&self, name: &str) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = Vec::new();
        for m in &self.modules {
            for &i in m
                .info
                .by_name
                .get(name)
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                let at = (
                    m.info.path.clone(),
                    m.info.syms[i].addr.wrapping_add(m.bias()),
                );
                if !out.contains(&at) {
                    out.push(at);
                }
            }
        }
        out
    }

    /// Why line tables are missing, for a `file:line` that resolves nowhere: an unreadable
    /// main binary, then the modules whose DWARF is missing (main only) or unreadable, at
    /// most `MAX_DWARF_NOTES`, then a count of the libraries without DWARF.
    fn dwarf_problems(&self) -> String {
        const MAX_DWARF_NOTES: usize = 4;
        let mut notes = Vec::new();
        if let Some(why) = &self.main_missing {
            notes.push(why.clone());
        }
        let mut without_dwarf = 0;
        for m in &self.modules {
            match &m.info.line_table().dwarf_error {
                Some(p) if m.is_main || !p.missing => {
                    notes.push(format!("{}: {}", m.info.path, p.text))
                }
                Some(_) => without_dwarf += 1,
                None => {}
            }
        }
        let more = notes.len().saturating_sub(MAX_DWARF_NOTES);
        notes.truncate(MAX_DWARF_NOTES);
        if more > 0 {
            notes.push(format!("{more} more modules with unreadable DWARF"));
        }
        if without_dwarf > 0 {
            notes.push(format!("{without_dwarf} libraries without DWARF"));
        }
        notes.iter().map(|n| format!("; {n}")).collect()
    }

    pub fn resolve_str(&self, raw: &str) -> Result<u64> {
        let s = raw.trim();
        if s.is_empty() {
            bail!("empty address");
        }
        if let Some(n) = parse_number(s) {
            return Ok(n);
        }
        if let Some((file, line)) = split_file_line(s) {
            for m in &self.modules {
                if let Some(rel) = m.info.addr_for_line(file, line) {
                    return Ok(rel.wrapping_add(m.bias()));
                }
            }
            bail!(
                "no code for {file}:{line} in the DWARF line tables of the loaded modules \
                 (built with -g?){}",
                self.dwarf_problems()
            );
        }
        let (base, delta) = split_offset(s)?;
        let (module_filter, name) = match base.split_once('!') {
            // `operator!` / `operator!=` are names, not a module prefix.
            Some((m, n)) if !m.ends_with("operator") => (Some(m), n),
            _ => (None, base),
        };
        if module_filter == Some("perf-map") {
            return Ok(self.perf_map_start(name)?.wrapping_add_signed(delta));
        }
        let modules: Vec<&Module> = self
            .modules
            .iter()
            .filter(|m| module_filter.is_none_or(|f| basename(&m.info.path) == f))
            .collect();
        if let (Some(module), []) = (module_filter, &modules[..]) {
            let failed = self
                .unloadable
                .iter()
                .find(|(path, _)| basename(path) == module);
            if let Some((path, why)) = failed {
                bail!(
                    "module {module} is mapped ({path}) but its symbols could not be loaded: {why}"
                );
            }
            bail!(
                "module {module} is not loaded (`{s}`); pass a loaded module's file name, \
                 as `lookup_symbol` lists it"
            );
        }
        let scope = match module_filter {
            Some(module) => module.to_string(),
            None => "the loaded modules".to_string(),
        };
        let (source_file, name) = self.split_source_file(name, &modules, &scope)?;
        // The main program first, then libraries in load order: the first module defining
        // the name wins, as the dynamic linker's lookup does for a global name.
        for m in modules {
            let found = m
                .info
                .find_by_name(name, source_file, m.bias())
                .map_err(|e| match module_filter {
                    Some(_) => e,
                    None => self.with_copies_elsewhere(e, m, name, source_file),
                })?;
            if let Some(i) = found {
                let addr = m.info.syms[i].addr.wrapping_add(m.bias());
                return Ok(addr.wrapping_add_signed(delta));
            }
        }
        if let Some(file) = source_file {
            bail!(
                "no symbol `{name}` starts in {file} (by the DWARF line tables of {scope}); \
                 use lookup_symbol to search, or pass a file:line or an address"
            );
        }
        let within = match module_filter {
            Some(module) => format!(" in {module}"),
            None => String::new(),
        };
        bail!(
            "unknown symbol `{name}`{within}; use lookup_symbol to search, pass an address, \
             or a register expression like $rsp+0x20"
        )
    }

    /// Whether every module in `found` (copies of one name) uses the program's copy
    /// `found[main]`, so a bare name can mean it; else why not. Only for data the program
    /// exports (`.dynsym`, default visibility), and for each other defining module:
    /// no `DT_SYMBOLIC`, its own copy exported, a data relocation (`GLOB_DAT`,
    /// `R_X86_64_64`, `COPY`) naming the symbol (or an alias the program exports at its
    /// copy's address too), and every slot relocated for it or for an alias at its
    /// address holding, in the live target, the program copy's address (plus the
    /// addend), as the dynamic linker filled it. Anything else (a function, whose calls may be bound or inlined inside
    /// the module, a slot holding the module's own copy, an unreadable slot) says no.
    fn program_copy_binds(
        &self,
        found: &[(&Module, &Sym)],
        main: usize,
        read_word: &mut dyn FnMut(u64) -> Option<u64>,
    ) -> std::result::Result<(), String> {
        let (pm, ps) = found[main];
        if found.iter().any(|(_, s)| s.func) {
            return Err(
                "a function defined in several modules: calls in a module may run its own \
                 copy, which its ELF file does not always show"
                    .into(),
            );
        }
        let program = basename(&pm.info.path);
        if !ps.exported {
            return Err(format!(
                "{program} does not export it, so each module uses its own copy"
            ));
        }
        let target = ps.addr.wrapping_add(pm.bias());
        for (j, (m, s)) in found.iter().enumerate() {
            if j == main {
                continue;
            }
            let module = basename(&m.info.path);
            if s.local {
                return Err(format!("{module}'s copy is file-local"));
            }
            if m.info.symbolic {
                return Err(format!(
                    "{module} is linked -Bsymbolic: it uses its own copy"
                ));
            }
            if !s.exported {
                return Err(format!(
                    "{module} does not export its copy (hidden, protected or local): it \
                     uses its own"
                ));
            }
            // Aliases at the copy's address: the name's own slots and theirs must all
            // point at the program's copy. A relocation counts as reaching the name when
            // it names it, or names an alias the program also exports at its copy's
            // address (`ld` defines a copy-relocated variable's aliases in the program:
            // libc relocates `__environ`, the program uses `environ`).
            let mut names: Vec<&str> = m
                .info
                .syms
                .iter()
                .filter(|a| a.addr == s.addr && !a.func)
                .map(Sym::raw)
                .collect();
            names.sort_unstable();
            names.dedup();
            let program_alias = |n: &str| {
                pm.info
                    .syms
                    .iter()
                    .any(|x| x.addr == ps.addr && x.exported && x.raw() == n)
            };
            let reached = names.iter().any(|n| {
                (*n == s.raw() || program_alias(n)) && m.info.data_relocs.contains_key(*n)
            });
            if !reached {
                return Err(format!(
                    "{module} has no dynamic relocation for it: it uses its own copy"
                ));
            }
            let slots: Vec<(u64, i64)> = names
                .iter()
                .filter_map(|n| m.info.data_relocs.get(*n))
                .flatten()
                .copied()
                .collect();
            for (offset, addend) in slots {
                let slot = offset.wrapping_add(m.bias());
                match read_word(slot) {
                    Some(v) if v == target.wrapping_add_signed(addend) => {}
                    Some(v) => {
                        return Err(format!(
                            "{module}'s slot at 0x{slot:x} holds 0x{v:x}, not {program}'s copy"
                        ))
                    }
                    None => return Err(format!("{module}'s slot at 0x{slot:x} is unreadable")),
                }
            }
        }
        Ok(())
    }

    /// Symbol `name` (in `module`, a file name such as `libc.so.6`, when given) for the
    /// expression evaluator (#441): its runtime address in the live mapping (the load
    /// bias of a PIE or a library under ASLR applied), `st_size` and kind. `Ok(None)`
    /// when no loaded module defines it. A name several modules define is refused, with
    /// the `module!name` of each ([`Self::program_copy_binds`] gives the one exception,
    /// for data). Thread-local variables are refused (their address differs per thread).
    /// `module!name` of a library not mapped yet is refused: a breakpoint condition is
    /// resolved when it is set, not when the library loads later. `read_word` reads 8
    /// bytes of the target's memory.
    pub fn eval_symbol(
        &self,
        module: Option<&str>,
        name: &str,
        read_word: &mut dyn FnMut(u64) -> Option<u64>,
    ) -> Result<Option<crate::eval::SymInfo>> {
        if module == Some("perf-map") {
            return Ok(Some(crate::eval::SymInfo {
                addr: self.perf_map_start(name)?,
                size: 0,
                func: true,
                module: Some(PERF_MAP_MODULE.to_string()),
            }));
        }
        let modules: Vec<&Module> = self
            .modules
            .iter()
            .filter(|m| module.is_none_or(|f| basename(&m.info.path) == f))
            .collect();
        if let (Some(module), []) = (module, &modules[..]) {
            if let Some((path, why)) = self
                .unloadable
                .iter()
                .find(|(path, _)| basename(path) == module)
            {
                bail!(
                    "module {module} is mapped ({path}) but its symbols could not be loaded: {why}"
                );
            }
            bail!(
                "module {module} is not loaded; name a loaded module's file name, as \
                 lookup_symbol lists it (a library loaded later, by dlopen, is looked up \
                 only once it is mapped: set the condition then)"
            );
        }
        // `file.c:name`, as the resolver's errors suggest it (#881).
        let scope = match module {
            Some(module) => module.to_string(),
            None => "the loaded modules".to_string(),
        };
        let (source_file, name) = self.split_source_file(name, &modules, &scope)?;
        let mut found: Vec<(&Module, &Sym)> = Vec::new();
        for &m in &modules {
            if let Some(i) = m.info.find_by_name(name, source_file, m.bias())? {
                found.push((m, &m.info.syms[i]));
            }
        }
        let main_copy = found.iter().position(|(m, _)| m.is_main);
        let mut why = String::new();
        let main_global = match main_copy {
            Some(i) if found.len() > 1 => match self.program_copy_binds(&found, i, read_word) {
                Ok(()) => Some(i),
                Err(reason) => {
                    why = format!(" ({reason})");
                    None
                }
            },
            _ => None,
        };
        let pick = match (found.len(), main_global) {
            (0, _) => {
                if let Some(m) = modules.iter().find(|m| m.info.tls.contains(name)) {
                    bail!(
                        "`{name}` is thread-local in {}: each thread has its own copy at a \
                         per-thread address, which the evaluator does not compute; read it \
                         in a thread with frame_locals, or with read_memory at the address \
                         that thread's code uses",
                        basename(&m.info.path)
                    );
                }
                return Ok(None);
            }
            (1, _) => 0,
            (_, Some(i)) => i,
            _ => {
                let rows: Vec<String> = found
                    .iter()
                    .map(|(m, s)| {
                        format!(
                            "{}!{name} at 0x{:x}",
                            basename(&m.info.path),
                            s.addr.wrapping_add(m.bias())
                        )
                    })
                    .collect();
                bail!(
                    "`{name}` is defined in {} modules: {}{why}; write module!name to pick one",
                    found.len(),
                    capped_list(&rows, ", ")
                );
            }
        };
        let (m, s) = found[pick];
        Ok(Some(crate::eval::SymInfo {
            addr: s.addr.wrapping_add(m.bias()),
            size: s.size,
            func: s.func,
            module: Some(basename(&m.info.path).to_string()),
        }))
    }

    /// `file:name` → `(Some(file), name)` when `file` is a source file in the line tables
    /// of `modules`, or names one of their compilation units (`scope` names them in the
    /// error). A file name may hold `:` itself
    /// (`./we:ird.cpp:weird`), so every split is tried and the longest known file wins.
    fn split_source_file<'a>(
        &self,
        s: &'a str,
        modules: &[&Module],
        scope: &str,
    ) -> Result<(Option<&'a str>, &'a str)> {
        let splits = file_qualifier_splits(s);
        if splits.is_empty() {
            return Ok((None, s));
        }
        // A file of data only has no line rows: its compilation unit names it (#881).
        // Line tables first, as they are already read; the DWARF only when none knows it.
        let known = splits
            .iter()
            .find(|(file, _)| modules.iter().any(|m| m.info.has_source_file(file)))
            .or_else(|| {
                splits
                    .iter()
                    .find(|(file, _)| modules.iter().any(|m| m.info.has_unit_named(file)))
            });
        if let Some(&(file, name)) = known {
            return Ok((Some(file), name));
        }
        let files: Vec<&str> = splits.iter().map(|(file, _)| *file).collect();
        let elsewhere: Vec<&str> = self
            .modules
            .iter()
            .filter(|m| !modules.iter().any(|f| std::ptr::eq(*f, *m)))
            .filter(|m| files.iter().any(|file| m.info.has_source_file(file)))
            .map(|m| basename(&m.info.path))
            .collect();
        let hint = match elsewhere[..] {
            [] => String::new(),
            _ => format!(
                " (other modules have it: {})",
                capped_list(&elsewhere, ", ")
            ),
        };
        bail!(
            "unknown symbol `{s}`: no source file {} in the DWARF line tables of {scope}{hint}; \
             use lookup_symbol to search, or pass a file:line or an address{}",
            files.join(" or "),
            self.dwarf_problems()
        )
    }

    /// `e` (module `found_in` failed to pick one copy of `name`) followed by the copies
    /// other modules define, which a bare name never reaches while `found_in` has one.
    fn with_copies_elsewhere(
        &self,
        e: anyhow::Error,
        found_in: &Module,
        name: &str,
        file: Option<&str>,
    ) -> anyhow::Error {
        let qualified = match file {
            Some(file) => format!("{file}:{name}"),
            None => name.to_string(),
        };
        let elsewhere: Vec<String> = self
            .modules
            .iter()
            .filter(|m| !std::ptr::eq(*m, found_in))
            .filter_map(|m| {
                let rows = m.info.copies(name, file, m.bias());
                let module = basename(&m.info.path);
                (!rows.is_empty())
                    .then(|| format!("{module}!{qualified} at {}", capped_list(&rows, ", ")))
            })
            .collect();
        if elsewhere.is_empty() {
            return e;
        }
        anyhow!(
            "{e:#}; other modules define it too: {}",
            capped_list(&elsewhere, "; ")
        )
    }

    /// Start of the perf map entry `name`, only outside every module: the target writes
    /// the perf map, so it never names code a module already covers.
    fn perf_map_start(&self, name: &str) -> Result<u64> {
        let map = self.perf_map.as_ref();
        let start = map
            .and_then(|p| p.entries().start_of(name))
            .ok_or_else(|| {
                let reading = map.and_then(PerfMap::reading_note);
                let reading = reading.map(|n| format!(" ({n})")).unwrap_or_default();
                anyhow!("no perf map entry `{name}` in /tmp/perf-<pid>.map{reading}")
            })?;
        if let Some(m) = self.module_at(start) {
            bail!(
                "perf map entry `{name}` at 0x{start:x} lies inside {}; perf map names \
                 only cover code outside mapped files",
                m.info.path
            );
        }
        Ok(start)
    }

    /// Symbols whose demangled or mangled name contains `needle`, main program first (at
    /// most `limit`).
    pub fn search(&self, needle: &str, limit: usize) -> Vec<Value> {
        let mut out = Vec::new();
        for m in &self.modules {
            for s in &m.info.syms {
                if out.len() >= limit {
                    return out;
                }
                if s.name.contains(needle) || s.mangled.as_ref().is_some_and(|r| r.contains(needle))
                {
                    let addr = s.addr.wrapping_add(m.bias());
                    let mut row = json!({
                        "name": s.name,
                        "addr": addr,
                        "addr_hex": format!("0x{addr:x}"),
                        "size": s.size,
                        "kind": if s.func { "function" } else { "data" },
                        "module": basename(&m.info.path),
                    });
                    if let Some(mangled) = &s.mangled {
                        row["mangled"] = json!(mangled);
                    }
                    out.push(row);
                }
            }
        }
        let entries = self.perf_map.as_ref().map(PerfMap::entries);
        let jit = entries.iter().flat_map(|e| e.by_start.iter());
        for (&start, e) in jit {
            if out.len() >= limit {
                break;
            }
            if e.name.contains(needle) {
                out.push(json!({
                    "name": format!("perf-map!{}", e.name),
                    "addr": start,
                    "addr_hex": format!("0x{start:x}"),
                    "size": e.end - start,
                    "kind": "function",
                    "module": PERF_MAP_MODULE,
                }));
            }
        }
        out
    }

    /// `{path, entries, bytes, truncated}` of the target's perf map, `None` when it has
    /// none.
    pub fn perf_map_summary(&self) -> Option<Value> {
        let p = self.perf_map.as_ref()?;
        Some(json!({
            "path": p.path,
            "entries": p.entries().by_start.len(),
            "bytes": p.bytes,
            "truncated": p.truncated,
            "reading": p.reading_to.is_some(),
        }))
    }

    /// Why perf map names may be missing while a background read is still parsing the
    /// target's perf map, else `None`.
    pub fn perf_map_reading(&self) -> Option<String> {
        self.perf_map.as_ref()?.reading_note()
    }

    /// Number of perf map entries starting in `[start, end)`.
    pub fn perf_map_entries_in(&self, start: u64, end: u64) -> usize {
        self.perf_map
            .as_ref()
            .map_or(0, |p| p.entries().by_start.range(start..end).count())
    }

    /// Whether `pc` is in an ELF32 module (#899).
    pub fn is_elf32_at(&self, pc: u64) -> bool {
        self.module_at(pc).is_some_and(|m| m.info.elf32)
    }

    /// Call-frame rule for `pc` from the owning module's `.eh_frame`.
    pub fn frame_rule(&self, pc: u64) -> Option<FrameRule> {
        self.frame_rule_or_why(pc).ok()
    }

    /// Like [`Self::frame_rule`], and when there is none, why: `Some` when `.eh_frame`
    /// covers `pc` with a CFA this unwinder cannot use (a DWARF expression that is not
    /// `rsp`/`rbp` plus a constant at `pc`, as in sigreturn trampolines, or another base
    /// register), `None` without CFI.
    pub fn frame_rule_or_why(
        &self,
        pc: u64,
    ) -> std::result::Result<FrameRule, Option<&'static str>> {
        use gimli::{EndianSlice, RunTimeEndian, UnwindSection};
        let m = self.module_at(pc).ok_or(None)?;
        let (data, eh_addr) = m.info.eh_frame.as_ref().ok_or(None)?;
        let endian = if m.info.little_endian {
            RunTimeEndian::Little
        } else {
            RunTimeEndian::Big
        };
        let mut eh = gimli::EhFrame::new(data, endian);
        if m.info.elf32 {
            eh.set_address_size(4);
        }
        let bases = gimli::BaseAddresses::default()
            .set_eh_frame(*eh_addr)
            .set_text(m.info.text_addr);
        let mut ctx = Box::new(gimli::UnwindContext::<usize>::new());
        let rel = pc.wrapping_sub(m.bias());
        let row = eh
            .unwind_info_for_address(
                &bases,
                &mut ctx,
                rel,
                gimli::EhFrame::<EndianSlice<'_, RunTimeEndian>>::cie_from_offset,
            )
            .map_err(|_| None)?;
        let elf32 = m.info.elf32;
        let (cfa_reg, cfa_offset) = match row.cfa() {
            gimli::CfaRule::RegisterAndOffset { register, offset } => {
                let Some(CfaBase::Reg(reg)) = cfa_base(*register, elf32) else {
                    return Err(Some("CFA is relative to a register other than rsp or rbp"));
                };
                (reg, *offset)
            }
            gimli::CfaRule::Expression(expr) => {
                let expr = expr.get(&eh).map_err(|_| None)?;
                register_plus_offset_cfa(expr, pc, elf32)
                    .ok_or(Some("CFA is a DWARF expression"))?
            }
        };
        let offset_of = |reg: gimli::Register| match row.register(reg) {
            Some(gimli::RegisterRule::Offset(n)) => Some(n),
            _ => None,
        };
        let saved_rule = |reg: gimli::Register| match row.register(reg) {
            None | Some(gimli::RegisterRule::SameValue) => SavedRule::Unchanged,
            Some(gimli::RegisterRule::Offset(n)) => SavedRule::At(n),
            Some(gimli::RegisterRule::ValOffset(n)) => SavedRule::CfaPlus(n),
            Some(gimli::RegisterRule::Register(r)) if elf32 => match i386_to_x86_64(r.0) {
                Some(n) => SavedRule::InRegister(n),
                None => SavedRule::Unknown("an unsupported rule"),
            },
            Some(gimli::RegisterRule::Register(r)) => SavedRule::InRegister(r.0),
            Some(gimli::RegisterRule::Undefined) => SavedRule::Unknown("undefined"),
            Some(gimli::RegisterRule::Expression(_) | gimli::RegisterRule::ValExpression(_)) => {
                SavedRule::Unknown("a DWARF expression")
            }
            Some(_) => SavedRule::Unknown("an unsupported rule"),
        };
        if elf32 {
            // i386 numbering: ebx and ebp take the rbx and rbp slots; r12-r15 do not exist
            // in 32-bit code.
            use gimli::X86 as R;
            return Ok(FrameRule {
                cfa_reg,
                cfa_offset,
                ra_offset: offset_of(R::RA),
                rbp_offset: offset_of(R::EBP),
                saved: [
                    saved_rule(R::EBX),
                    saved_rule(R::EBP),
                    SavedRule::Unchanged,
                    SavedRule::Unchanged,
                    SavedRule::Unchanged,
                    SavedRule::Unchanged,
                ],
                word: 4,
                esi_edi: Some([saved_rule(R::ESI), saved_rule(R::EDI)]),
            });
        }
        use gimli::X86_64 as R;
        Ok(FrameRule {
            cfa_reg,
            cfa_offset,
            ra_offset: offset_of(R::RA),
            rbp_offset: offset_of(R::RBP),
            saved: [R::RBX, R::RBP, R::R12, R::R13, R::R14, R::R15].map(saved_rule),
            word: 8,
            esi_edi: None,
        })
    }

    /// Whether the `.eh_frame` FDE covering `pc` belongs to a signal trampoline (its
    /// CIE has the `S` augmentation, as glibc's `__restore_rt` has); `None` when no FDE
    /// covers `pc`.
    pub fn fde_is_signal_frame(&self, pc: u64) -> Option<bool> {
        use gimli::{EndianSlice, RunTimeEndian, UnwindSection};
        let m = self.module_at(pc)?;
        let (data, eh_addr) = m.info.eh_frame.as_ref()?;
        let endian = if m.info.little_endian {
            RunTimeEndian::Little
        } else {
            RunTimeEndian::Big
        };
        let mut eh = gimli::EhFrame::new(data, endian);
        if m.info.elf32 {
            eh.set_address_size(4);
        }
        let bases = gimli::BaseAddresses::default()
            .set_eh_frame(*eh_addr)
            .set_text(m.info.text_addr);
        let fde = eh
            .fde_for_address(
                &bases,
                pc.wrapping_sub(m.bias()),
                gimli::EhFrame::<EndianSlice<'_, RunTimeEndian>>::cie_from_offset,
            )
            .ok()?;
        Some(fde.cie().is_signal_trampoline())
    }

    /// The ELF path, module-relative address and load bias for runtime `addr`.
    pub fn module_of(&self, addr: u64) -> Option<(String, u64, u64)> {
        let m = self.module_at(addr)?;
        Some((m.info.path.clone(), addr.wrapping_sub(m.bias()), m.bias()))
    }

    /// The library variable whose copy is the data symbol starting at `addr` (#881): a
    /// copy-relocated global (`stdout` in a PIE) is only declared in the program's DWARF,
    /// and its type is the defining library's. `None` when no data symbol starts at
    /// `addr`; `Err` (why, for the error) when the one there is not the target of an
    /// `R_X86_64_COPY` relocation, or not exactly one other module defines it.
    pub fn copy_relocation_at(&self, addr: u64) -> Option<std::result::Result<CopySource, String>> {
        let m = self.module_at(addr)?;
        let rel = addr.wrapping_sub(m.bias());
        let here: Vec<&Sym> = m
            .info
            .syms
            .iter()
            .filter(|s| s.addr == rel && !s.func && s.size > 0)
            .collect();
        let first = here.first()?;
        let module = basename(&m.info.path);
        let Some(copy) = here.iter().find(|s| {
            m.info
                .copy_relocs
                .get(s.raw())
                .is_some_and(|at| at.contains(&rel))
        }) else {
            return Some(Err(format!(
                "{} is defined in {module} without a DWARF variable, and is not the target \
                 of an R_X86_64_COPY relocation there, so no library's type applies",
                first.name
            )));
        };
        let name = copy.raw();
        let definers: Vec<(&Module, &Sym)> = self
            .modules
            .iter()
            .filter(|o| !std::ptr::eq(*o, m))
            .flat_map(|o| {
                o.info
                    .by_name
                    .get(name)
                    .into_iter()
                    .flatten()
                    .map(move |&i| (o, &o.info.syms[i]))
            })
            .filter(|(_, s)| !s.func && s.exported)
            .collect();
        match &definers[..] {
            [(lib, s)] => Some(Ok(CopySource {
                name: name.to_string(),
                copy_size: copy.size,
                lib: lib.info.path.clone(),
                lib_rel: s.addr,
                lib_size: s.size,
            })),
            [] => Some(Err(format!(
                "{name} in {module} is the target of an R_X86_64_COPY relocation, but no \
                 other loaded module exports it"
            ))),
            many => {
                let rows: Vec<String> = many
                    .iter()
                    .map(|(lib, _)| format!("{}!{name}", basename(&lib.info.path)))
                    .collect();
                Some(Err(format!(
                    "{name} in {module} is the target of an R_X86_64_COPY relocation, and \
                     {} libraries define it: {}; print one with lib.so!name",
                    many.len(),
                    rows.join(", ")
                )))
            }
        }
    }

    /// Path of the main program's ELF file, or why it has none: never another module
    /// (#744), which would read a library's DWARF or vtables as the program's.
    pub fn main_module_path(&self) -> std::result::Result<String, String> {
        if let Some(why) = &self.main_missing {
            return Err(why.clone());
        }
        self.modules
            .iter()
            .find(|m| m.is_main)
            .map(|m| m.info.path.clone())
            .ok_or_else(|| "no mapped ELF module is the target's main executable".into())
    }

    /// Number of modules with symbols (for diagnostics).
    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    /// `debug_info_status` rows, main module first: where each module's DWARF comes from,
    /// then the mapped files whose ELF could not be read.
    pub fn debug_info_status(&self) -> Vec<Value> {
        let mut rows: Vec<Value> = self
            .modules
            .iter()
            .map(|m| m.info.debug_status(m.is_main))
            .collect();
        rows.extend(self.unloadable.iter().map(|(path, why)| {
            json!({
                "path": path,
                "main": false,
                "build_id": null,
                "debug_source": DebugSource::None.as_str(),
                "debug_file": null,
                "has_lines": false,
                "has_types": false,
                "rejected": [],
                "note": format!("unreadable ELF: {why}"),
            })
        }));
        rows
    }
}

/// What a CFA's base register is: rsp or rbp (esp or ebp in an ELF32 module, #899), or
/// the pc.
enum CfaBase {
    Reg(CfaReg),
    Pc,
}

fn cfa_base(register: gimli::Register, elf32: bool) -> Option<CfaBase> {
    if elf32 {
        return match register {
            gimli::X86::ESP => Some(CfaBase::Reg(CfaReg::Rsp)),
            gimli::X86::EBP => Some(CfaBase::Reg(CfaReg::Rbp)),
            gimli::X86::RA => Some(CfaBase::Pc),
            _ => None,
        };
    }
    match register {
        gimli::X86_64::RSP => Some(CfaBase::Reg(CfaReg::Rsp)),
        gimli::X86_64::RBP => Some(CfaBase::Reg(CfaReg::Rbp)),
        gimli::X86_64::RA => Some(CfaBase::Pc),
        _ => None,
    }
}

/// An i386 DWARF register number (eax..edi, 0-7) as the x86-64 number of the register
/// that holds it in the 64-bit view of a 32-bit process (eax is rax's low half).
pub fn i386_to_x86_64(n: u16) -> Option<u16> {
    // eax ecx edx ebx esp ebp esi edi -> rax rcx rdx rbx rsp rbp rsi rdi
    [0, 2, 1, 3, 7, 6, 4, 5].get(n as usize).copied()
}

/// A CFA expression that comes down to `rsp` or `rbp` plus a constant once `rip` is `pc`.
/// That covers ld's lazy `.plt` rule, `rsp + 8 + ((rip & 15) >= 11 ? 8 : 0)`: the stub's
/// `push` has run from offset 11 on.
fn register_plus_offset_cfa<R: gimli::Reader>(
    expr: gimli::Expression<R>,
    pc: u64,
    elf32: bool,
) -> Option<(CfaReg, i64)> {
    use gimli::Operation as Op;
    #[derive(Clone, Copy)]
    enum Val {
        Const(u64),
        Reg(CfaReg, i64),
    }
    let encoding = gimli::Encoding {
        format: gimli::Format::Dwarf32,
        version: 4,
        address_size: if elf32 { 4 } else { 8 },
    };
    let mut ops = expr.operations(encoding);
    let mut stack: Vec<Val> = Vec::new();
    while let Some(op) = ops.next().ok()? {
        let pushed = match op {
            Op::UnsignedConstant { value } => Val::Const(value),
            Op::SignedConstant { value } => Val::Const(value as u64),
            Op::RegisterOffset {
                register, offset, ..
            } => match cfa_base(register, elf32)? {
                CfaBase::Reg(r) => Val::Reg(r, offset),
                CfaBase::Pc => Val::Const(pc.wrapping_add_signed(offset)),
            },
            Op::PlusConstant { value } => match stack.pop()? {
                Val::Const(a) => Val::Const(a.wrapping_add(value)),
                Val::Reg(r, o) => Val::Reg(r, o.wrapping_add(value as i64)),
            },
            Op::Plus => match (stack.pop()?, stack.pop()?) {
                (Val::Const(a), Val::Const(b)) => Val::Const(a.wrapping_add(b)),
                (Val::Const(c), Val::Reg(r, o)) | (Val::Reg(r, o), Val::Const(c)) => {
                    Val::Reg(r, o.wrapping_add(c as i64))
                }
                _ => return None,
            },
            Op::Minus => match (stack.pop()?, stack.pop()?) {
                (Val::Const(b), Val::Const(a)) => Val::Const(a.wrapping_sub(b)),
                (Val::Const(c), Val::Reg(r, o)) => Val::Reg(r, o.wrapping_sub(c as i64)),
                _ => return None,
            },
            Op::And
            | Op::Or
            | Op::Shl
            | Op::Shr
            | Op::Ge
            | Op::Gt
            | Op::Le
            | Op::Lt
            | Op::Eq
            | Op::Ne => {
                let (Val::Const(b), Val::Const(a)) = (stack.pop()?, stack.pop()?) else {
                    return None;
                };
                let (sa, sb) = (a as i64, b as i64);
                Val::Const(match op {
                    Op::And => a & b,
                    Op::Or => a | b,
                    Op::Shl => a.checked_shl(b.try_into().ok()?).unwrap_or(0),
                    Op::Shr => a.checked_shr(b.try_into().ok()?).unwrap_or(0),
                    Op::Ge => u64::from(sa >= sb),
                    Op::Gt => u64::from(sa > sb),
                    Op::Le => u64::from(sa <= sb),
                    Op::Lt => u64::from(sa < sb),
                    Op::Eq => u64::from(a == b),
                    _ => u64::from(a != b),
                })
            }
            _ => return None,
        };
        stack.push(pushed);
    }
    match stack.as_slice() {
        [Val::Reg(r, o)] => Some((*r, *o)),
        _ => None,
    }
}

pub(crate) fn parse_number(s: &str) -> Option<u64> {
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u64::from_str_radix(&h.replace('_', ""), 16).ok();
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse().ok();
    }
    None
}

/// `py/objarray.c:130` → `("py/objarray.c", 130)`. Symbols never contain `:` in C;
/// Rust paths use `::`, which is rejected here.
pub(crate) fn split_file_line(s: &str) -> Option<(&str, u32)> {
    let (file, line) = s.rsplit_once(':')?;
    if file.is_empty() || file.ends_with(':') || !file.contains('.') {
        return None;
    }
    Some((file, line.trim().parse().ok()?))
}

/// Every way to read `s` as `file:name`, a symbol defined in that source file, longest
/// file first: `./we:ird.cpp:weird` → `("./we:ird.cpp", "weird")`, `("./we",
/// "ird.cpp:weird")`. The file needs a `.` and no `(`, `<` or space, and neither side of
/// the split may touch another `:`, so C++ names (`ns::f`, `(anonymous namespace)::f`)
/// are never split.
fn file_qualifier_splits(s: &str) -> Vec<(&str, &str)> {
    s.match_indices(':')
        .rev()
        .map(|(i, _)| (&s[..i], &s[i + 1..]))
        .filter(|(file, name)| {
            !name.is_empty()
                && !name.starts_with(':')
                && !file.ends_with(':')
                && file.contains('.')
                && !file.contains(['(', '<', ' '])
        })
        .collect()
}

/// `name+0x10` / `name-8` / `name` → `(name, signed delta)`.
fn split_offset(s: &str) -> Result<(&str, i64)> {
    // Only a number after the last +/- is an offset: `operator+`, `operator-=` and
    // `operator->` are C++ names.
    let Some(pos) = s.rfind(['+', '-']) else {
        return Ok((s, 0));
    };
    let (name, rest) = s.split_at(pos);
    let Some(n) = parse_number(rest[1..].trim()) else {
        return Ok((s, 0));
    };
    if pos == 0 {
        bail!("address `{s}` has no symbol before the offset");
    }
    let sign = if rest.starts_with('-') { -1 } else { 1 };
    Ok((
        name.trim(),
        sign * i64::try_from(n).context("offset too large")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ELFCOMPRESS_ZLIB: u32 = 1;
    const ELFCOMPRESS_ZSTD: u32 = 2;

    /// A relocatable ELF64 whose only section, `name`, is `SHF_COMPRESSED`: an `Elf64_Chdr`
    /// of type `ch_type` claiming `claimed_size` bytes, then `payload`.
    fn elf_with_compressed_section(
        name: &str,
        ch_type: u32,
        claimed_size: u64,
        payload: &[u8],
    ) -> Vec<u8> {
        const SHF_COMPRESSED: u64 = 0x800;
        let mut chdr = Vec::new();
        chdr.extend(ch_type.to_le_bytes());
        chdr.extend(0u32.to_le_bytes()); // ch_reserved
        chdr.extend(claimed_size.to_le_bytes());
        chdr.extend(1u64.to_le_bytes()); // ch_addralign
        chdr.extend(payload);
        let shstrtab = format!("\0{name}\0.shstrtab\0").into_bytes();
        let chdr_off = 64u64;
        let strtab_off = chdr_off + chdr.len() as u64;
        let shoff = (strtab_off + shstrtab.len() as u64).next_multiple_of(8);

        let mut elf = Vec::new();
        elf.extend(*b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
        elf.extend(1u16.to_le_bytes()); // e_type: ET_REL
        elf.extend(62u16.to_le_bytes()); // e_machine: x86-64
        elf.extend(1u32.to_le_bytes());
        elf.extend(0u64.to_le_bytes()); // e_entry
        elf.extend(0u64.to_le_bytes()); // e_phoff
        elf.extend(shoff.to_le_bytes());
        elf.extend(0u32.to_le_bytes()); // e_flags
        for half in [64u16, 0, 0, 64, 3, 2] {
            // ehsize, phentsize, phnum, shentsize, shnum, shstrndx
            elf.extend(half.to_le_bytes());
        }
        elf.extend(&chdr);
        elf.extend(&shstrtab);
        elf.resize(shoff as usize, 0);
        let mut shdr = |name: u32, kind: u32, flags: u64, off: u64, size: u64| {
            elf.extend(name.to_le_bytes());
            elf.extend(kind.to_le_bytes());
            elf.extend(flags.to_le_bytes());
            elf.extend(0u64.to_le_bytes()); // sh_addr
            elf.extend(off.to_le_bytes());
            elf.extend(size.to_le_bytes());
            elf.extend([0u8; 8]); // sh_link, sh_info
            elf.extend(1u64.to_le_bytes()); // sh_addralign
            elf.extend(0u64.to_le_bytes()); // sh_entsize
        };
        shdr(0, 0, 0, 0, 0);
        shdr(1, 1, SHF_COMPRESSED, chdr_off, chdr.len() as u64);
        let strtab_name = 2 + name.len() as u32;
        shdr(strtab_name, 3, 0, strtab_off, shstrtab.len() as u64);
        elf
    }

    /// A relocatable x86-64 ELF64 holding `sections` (name, bytes), uncompressed.
    fn elf_with_sections(sections: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut names = Vec::new();
        for (name, _) in sections {
            names.push(shstrtab.len() as u32);
            shstrtab.extend(name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name = shstrtab.len() as u32;
        shstrtab.extend(b".shstrtab\0");
        let mut body = Vec::new();
        let mut offsets = Vec::new();
        for (_, data) in sections {
            offsets.push(64 + body.len() as u64);
            body.extend(data);
        }
        let shstrtab_off = 64 + body.len() as u64;
        body.extend(&shstrtab);
        let shoff = (64 + body.len() as u64).next_multiple_of(8);
        let shnum = sections.len() as u16 + 2;

        let mut elf = Vec::new();
        elf.extend(*b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
        elf.extend(1u16.to_le_bytes()); // e_type: ET_REL
        elf.extend(62u16.to_le_bytes()); // e_machine: x86-64
        elf.extend(1u32.to_le_bytes());
        elf.extend(0u64.to_le_bytes()); // e_entry
        elf.extend(0u64.to_le_bytes()); // e_phoff
        elf.extend(shoff.to_le_bytes());
        elf.extend(0u32.to_le_bytes()); // e_flags
        for half in [64u16, 0, 0, 64, shnum, shnum - 1] {
            // ehsize, phentsize, phnum, shentsize, shnum, shstrndx
            elf.extend(half.to_le_bytes());
        }
        elf.extend(&body);
        elf.resize(shoff as usize, 0);
        let mut shdr = |name: u32, kind: u32, off: u64, size: u64| {
            elf.extend(name.to_le_bytes());
            elf.extend(kind.to_le_bytes());
            elf.extend(0u64.to_le_bytes()); // sh_flags
            elf.extend(0u64.to_le_bytes()); // sh_addr
            elf.extend(off.to_le_bytes());
            elf.extend(size.to_le_bytes());
            elf.extend([0u8; 8]); // sh_link, sh_info
            elf.extend(1u64.to_le_bytes()); // sh_addralign
            elf.extend(0u64.to_le_bytes()); // sh_entsize
        };
        shdr(0, 0, 0, 0);
        for (i, (_, data)) in sections.iter().enumerate() {
            shdr(names[i], 1, offsets[i], data.len() as u64);
        }
        shdr(shstrtab_name, 3, shstrtab_off, shstrtab.len() as u64);
        elf
    }

    /// The `.debug_*` sections of one unit holding `int` and `struct local_t`. With `dwz`, the unit's own name
    /// is a reference into a supplementary file's strings (`DW_FORM_strp_sup`, which
    /// reads as dwz's `DW_FORM_GNU_strp_alt` does) and `int` refers to a type there
    /// (`DW_FORM_ref_sup4`, read as `DW_FORM_GNU_ref_alt`).
    fn one_unit_dwarf(dwz: bool) -> Vec<(&'static str, Vec<u8>)> {
        use gimli::write::{self, AttributeValue as V, LineProgram};
        let encoding = gimli::Encoding {
            format: gimli::Format::Dwarf32,
            version: 4,
            address_size: 8,
        };
        let mut out = write::Dwarf::new();
        let id = out
            .units
            .add(write::Unit::new(encoding, LineProgram::none()));
        let unit = out.units.get_mut(id);
        let root = unit.root();
        let name = match dwz {
            true => V::DebugStrRefSup(gimli::DebugStrOffset(0x10)),
            false => V::String(b"one.c".to_vec()),
        };
        unit.get_mut(root).set(gimli::DW_AT_name, name);
        let int = unit.add(root, gimli::DW_TAG_base_type);
        let die = unit.get_mut(int);
        die.set(gimli::DW_AT_name, V::String(b"int".to_vec()));
        die.set(gimli::DW_AT_byte_size, V::Udata(4));
        die.set(gimli::DW_AT_encoding, V::Encoding(gimli::DW_ATE_signed));
        let local = unit.add(root, gimli::DW_TAG_structure_type);
        let die = unit.get_mut(local);
        die.set(gimli::DW_AT_name, V::String(b"local_t".to_vec()));
        die.set(gimli::DW_AT_byte_size, V::Udata(8));
        if dwz {
            let var = unit.add(root, gimli::DW_TAG_variable);
            let die = unit.get_mut(var);
            die.set(gimli::DW_AT_name, V::String(b"shared".to_vec()));
            die.set(
                gimli::DW_AT_type,
                V::DebugInfoRefSup(gimli::DebugInfoOffset(0x2d)),
            );
        }
        let mut sections =
            write::Sections::new(write::EndianVec::new(gimli::RunTimeEndian::Little));
        out.write(&mut sections).unwrap();
        [gimli::SectionId::DebugInfo, gimli::SectionId::DebugAbbrev]
            .into_iter()
            .filter_map(|id| {
                let bytes = sections.get(id)?.slice().to_vec();
                (!bytes.is_empty()).then_some((id.name(), bytes))
            })
            .collect()
    }

    /// `.gnu_debugaltlink` contents: the alt file's path, NUL, its build-id.
    fn alt_link(path: &str, build_id: &[u8]) -> Vec<u8> {
        let mut link = path.as_bytes().to_vec();
        link.push(0);
        link.extend(build_id);
        link
    }

    /// #873: the least recently used entry goes when the map is full, so one in use
    /// stays however many others pass through; replacing a key evicts nothing.
    #[test]
    fn lru_map_evicts_the_entry_used_longest_ago() {
        let mut map = LruMap::new(3);
        map.insert("hot", 0);
        for i in 0..100 {
            map.insert(if i % 2 == 0 { "a" } else { "b" }, i);
            map.insert(["c", "d", "e"][i % 3], i);
            assert_eq!(map.get(&"hot"), Some(&0), "step {i}");
            assert!(map.len() <= 3, "step {i}");
        }
        // Full: "hot" and the two most recent. Setting a key held again keeps the rest.
        let mut map = LruMap::new(2);
        map.insert("x", 1);
        map.insert("y", 2);
        map.insert("x", 3);
        assert_eq!(
            (map.get(&"x").copied(), map.get(&"y").copied()),
            (Some(3), Some(2))
        );
        // Without a use since, the older of two goes first.
        map.insert("z", 4);
        assert_eq!(map.get(&"x"), None);
        assert_eq!(
            (map.get(&"y").copied(), map.get(&"z").copied()),
            (Some(2), Some(4))
        );
        // A cap of 0 still holds one entry.
        let mut one = LruMap::new(0);
        one.insert(1, ());
        one.insert(2, ());
        assert_eq!(
            (one.get(&1).copied(), one.get(&2).copied(), one.len()),
            (None, Some(()), 1)
        );
    }

    /// #873: the readability answer of a module in use survives a process mapping more
    /// files than the cache holds; the cache used to clear itself on overflow, so every
    /// module was checked again from scratch on each pass.
    #[test]
    fn readable_answer_in_use_survives_cache_overflow() {
        // Alone: the overflow would drop the answers other tests just took.
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let dir = crate::review::test_support::scratch("readable-lru");
        let elf = elf_with_sections(&one_unit_dwarf(false));
        let path = |i: usize| dir.join(format!("m{i}.o")).display().to_string();
        let count = MAX_REMEMBERED_FAILURES * 2;
        for i in 0..=count {
            fs::write(path(i), &elf).unwrap();
        }
        // Read only once settled, so their answers are remembered.
        std::thread::sleep(SETTLE_FINE * 3);
        let hot = path(0);
        let module = DwarfFileId::new(&hot, &fs::metadata(&hot).unwrap(), None);
        assert!(readable_debug_info(&hot, true).result.is_ok());
        for i in 1..=count {
            let cold = path(i);
            assert!(readable_debug_info(&cold, true).result.is_ok(), "{cold}");
            assert!(
                remembered_readable(&hot, &module).is_some(),
                "the module in use was dropped after {i} others"
            );
        }
        let cold = path(1);
        let first = DwarfFileId::new(&cold, &fs::metadata(&cold).unwrap(), None);
        assert!(
            remembered_readable(&cold, &first).is_none(),
            "the least recently used answer goes"
        );
        // Answers for files that fail to load are bounded the same way.
        assert!(DWARF_FAILURES.lock().unwrap().len() <= MAX_REMEMBERED_FAILURES);
        let _ = fs::remove_dir_all(&dir);
    }

    /// #873: a dwz-compressed file (`.gnu_debugaltlink`, with `DW_FORM_GNU_strp_alt` and
    /// `DW_FORM_GNU_ref_alt` references into the shared file) reads, names its shared
    /// file, and a lookup that misses or fails says the shared file is not loaded rather
    /// than claiming the name is not there.
    #[test]
    fn dwz_shared_file_is_named_and_misses_say_why() {
        let dir = crate::review::test_support::scratch("dwz-alt");
        let mut sections = one_unit_dwarf(true);
        let id = [0xab, 0x12, 0x00, 0xff];
        sections.push((
            ".gnu_debugaltlink",
            alt_link("/usr/lib/debug/.dwz/x86_64-linux-gnu/fix.debug", &id),
        ));
        let dwz = dir.join("dwz.o").display().to_string();
        fs::write(&dwz, elf_with_sections(&sections)).unwrap();
        let plain = dir.join("plain.o").display().to_string();
        fs::write(&plain, elf_with_sections(&one_unit_dwarf(false))).unwrap();
        let shared = "/usr/lib/debug/.dwz/x86_64-linux-gnu/fix.debug (build-id ab1200ff)";

        let readable = readable_debug_info(&dwz, false);
        assert_eq!(readable.result, Ok(()));
        assert_eq!(readable.dwz_alt.as_deref(), Some(shared));
        assert_eq!(readable_debug_info(&plain, false).dwz_alt, None);

        // A miss names the shared file; so does a failure, keeping its cause.
        let miss = format!("{:#}", with_dwarf(&dwz, |_| Ok(None::<()>)).unwrap_err());
        assert!(
            miss.contains(&format!("{dwz} uses dwz, which is not supported"))
                && miss.contains(&format!("shared file {shared} (.gnu_debugaltlink)")),
            "{miss}"
        );
        let failed = with_dwarf(&dwz, |_| -> Result<Option<()>> { bail!("bad DIE") });
        let failed = format!("{:#}", failed.unwrap_err());
        assert!(
            failed.contains("uses dwz") && failed.ends_with("bad DIE"),
            "{failed}"
        );
        // A hit is a hit, and a file without dwz still misses quietly.
        assert_eq!(with_dwarf(&dwz, |_| Ok(Some(7))).unwrap(), Some(7));
        assert_eq!(with_dwarf(&plain, |_| Ok(None::<()>)).unwrap(), None);

        // A type in the unit itself reads; one only in the shared file is a miss that
        // says why.
        assert_eq!(type_size_in(&dwz, "local_t"), Ok(Some(8)));
        assert_eq!(type_size_in(&plain, "local_t"), Ok(Some(8)));
        assert_eq!(type_size_in(&plain, "shared_t"), Err("not found".into()));
        let missing = type_size_in(&dwz, "shared_t").unwrap_err();
        assert!(missing.contains("uses dwz"), "{missing}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// #873: a `.gnu_debugaltlink` whose DWARF never refers into the shared file (no alt
    /// or sup forms; `objcopy --add-gnu-debugaltlink` adds such a link) blames nothing on
    /// dwz: misses stay plain misses, and `debug_info_status` names no shared file.
    #[test]
    fn a_dwz_link_without_alt_forms_blames_nothing_on_dwz() {
        let dir = crate::review::test_support::scratch("dwz-link-only");
        let mut sections = one_unit_dwarf(false);
        sections.push((
            ".gnu_debugaltlink",
            alt_link("/usr/lib/debug/.dwz/x86_64-linux-gnu/fix.debug", &[1, 2]),
        ));
        let linked = dir.join("linked.o").display().to_string();
        fs::write(&linked, elf_with_sections(&sections)).unwrap();
        let readable = readable_debug_info(&linked, false);
        assert_eq!(readable.result, Ok(()));
        assert_eq!(readable.dwz_alt, None);
        assert_eq!(with_dwarf(&linked, |_| Ok(None::<()>)).unwrap(), None);
        assert_eq!(type_size_in(&linked, "local_t"), Ok(Some(8)));
        assert_eq!(type_size_in(&linked, "shared_t"), Err("not found".into()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn alt_forms_are_found_in_any_abbreviation_table() {
        // Two tables: the first plain (DW_AT_name / DW_FORM_string, DW_AT_byte_size /
        // DW_FORM_implicit_const 8), the second with DW_AT_type / DW_FORM_GNU_ref_alt.
        let plain = [1, 0x24, 0, 0x03, 0x08, 0x0b, 0x21, 0x08, 0, 0, 0];
        assert!(!abbrevs_use_alt_forms(&plain));
        assert!(!abbrevs_use_alt_forms(&[]));
        let mut both = plain.to_vec();
        both.extend([1, 0x34, 0, 0x49, 0xa0, 0x3e, 0, 0, 0]);
        assert!(abbrevs_use_alt_forms(&both));
        // DW_FORM_strp_sup, DW_FORM_indirect, and a table cut short.
        assert!(abbrevs_use_alt_forms(&[1, 0x11, 1, 0x03, 0x1d, 0, 0, 0]));
        assert!(abbrevs_use_alt_forms(&[1, 0x11, 1, 0x03, 0x16, 0, 0, 0]));
        assert!(abbrevs_use_alt_forms(&[1, 0x11, 1, 0x03]));
    }

    /// `.gnu_debugaltlink` contents read leniently: a path without a build-id, control
    /// characters dropped, nothing without a NUL or a path.
    #[test]
    fn dwz_alt_link_parsing() {
        assert_eq!(
            parse_alt_link(b"/a/b.debug\0").as_deref(),
            Some("/a/b.debug")
        );
        assert_eq!(
            parse_alt_link(b"/a/\x1b[2Jb\0\x01\x02").as_deref(),
            Some("/a/[2Jb (build-id 0102)")
        );
        assert_eq!(parse_alt_link(b"/a/b.debug"), None);
        assert_eq!(parse_alt_link(b"\0\x01"), None);
        assert_eq!(parse_alt_link(b""), None);
    }

    /// The size of type `name` as `type_layout` reads it from the DWARF of `path`, or
    /// the error.
    fn type_size_in(path: &str, name: &str) -> std::result::Result<Option<u64>, String> {
        match with_dwarf(path, |dwarf| find_type_layout(dwarf, name, 0, None)) {
            Ok(Some(Ok((_, size, _)))) => Ok(size),
            Ok(Some(Err(e))) => Err(e),
            Ok(None) => Err("not found".into()),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    #[test]
    fn compressed_dwarf_section_over_the_size_caps_is_refused() {
        let data = elf_with_compressed_section(".debug_info", ELFCOMPRESS_ZLIB, 1 << 40, b"junk");
        let file = object::File::parse(&*data).unwrap();
        assert_eq!(dwarf_storage(&file), ".debug_info compressed with zlib");
        let err = format!("{:#}", dwarf_sections(&file, None).unwrap_err());
        assert!(
            err.contains(".debug_info claims 1099511627776 bytes uncompressed")
                && err.contains("268435456-byte limit per DWARF section"),
            "{err}"
        );
        let max = MAX_DWARF_SECTION_BYTES;
        check_uncompressed_size("s", max + 1, MAX_DWARF_TOTAL_BYTES).unwrap_err();
        assert_eq!(
            check_uncompressed_size("s", max, MAX_DWARF_TOTAL_BYTES).unwrap(),
            max as usize
        );
        let over_total = check_uncompressed_size(".debug_str", max, max - 1).unwrap_err();
        assert!(
            over_total
                .to_string()
                .contains("limit for all DWARF sections"),
            "{over_total}"
        );
    }

    #[test]
    fn a_large_claimed_size_is_not_allocated_before_the_data_proves_it() {
        // A header claiming the per-section maximum over a few junk bytes fails at once,
        // without first filling a 256 MiB buffer.
        let size = MAX_DWARF_SECTION_BYTES;
        for ch_type in [ELFCOMPRESS_ZLIB, ELFCOMPRESS_ZSTD] {
            let data = elf_with_compressed_section(".debug_info", ch_type, size, b"junk");
            let file = object::File::parse(&*data).unwrap();
            let started = std::time::Instant::now();
            let err = format!("{:#}", dwarf_sections(&file, None).unwrap_err());
            assert!(err.contains("failed to decompress"), "{err}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "{err}"
            );
        }
    }

    #[test]
    fn zlib_sections_must_end_with_a_valid_checksum_at_the_claimed_size() {
        use std::io::Write as _;
        let plain: Vec<u8> = (0..50_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&plain).unwrap();
        let packed = enc.finish().unwrap();
        assert_eq!(inflate_zlib(&packed, plain.len()).unwrap(), plain);

        let mut bad_adler = packed.clone();
        *bad_adler.last_mut().unwrap() ^= 0xff;
        inflate_zlib(&bad_adler, plain.len()).unwrap_err();
        let truncated = &packed[..packed.len() - 8];
        let err = inflate_zlib(truncated, plain.len()).unwrap_err();
        assert!(err.to_string().contains("ends early"), "{err}");
        let err = inflate_zlib(&packed, plain.len() - 1).unwrap_err();
        assert!(err.to_string().contains("inflates past"), "{err}");
        let err = inflate_zlib(&packed, plain.len() + 1).unwrap_err();
        assert!(err.to_string().contains("not the"), "{err}");
    }

    #[test]
    fn zstd_sections_must_match_their_checksum_and_claimed_size() {
        let plain: Vec<u8> = (0..50_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let packed = ruzstd::encoding::compress_to_vec(
            &plain[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert_eq!(decode_zstd(&packed, plain.len()).unwrap(), plain);
        let mut bad_sum = packed.clone();
        *bad_sum.last_mut().unwrap() ^= 0xff;
        let err = decode_zstd(&bad_sum, plain.len()).unwrap_err();
        assert!(err.to_string().contains("checksum"), "{err}");
        let err = decode_zstd(&packed, plain.len() - 1).unwrap_err();
        assert!(err.to_string().contains("decodes past"), "{err}");
        decode_zstd(&packed, plain.len() + 1).unwrap_err();
        decode_zstd(&packed[..packed.len() / 2], plain.len()).unwrap_err();
    }

    /// Rows of one sequence: `(addr, line)`, the last one the end_sequence row.
    fn sequence(rows: &[(u64, u32)]) -> Vec<LineRow> {
        rows.iter()
            .enumerate()
            .map(|(i, &(addr, line))| LineRow {
                addr,
                file: 0,
                line,
                is_stmt: true,
                end_sequence: i + 1 == rows.len(),
                sequence_end: u64::MAX,
            })
            .collect()
    }

    #[test]
    fn a_pc_past_an_end_sequence_row_has_no_line() {
        // gcc -O2: main's .text.startup sequence ends at 0x105c with a line-9 row at that
        // same address, and crt's `_start` follows at 0x1060. The other functions' sequence
        // starts at 0x1150.
        let mut lines = Vec::new();
        push_sequence(
            &mut lines,
            &mut sequence(&[(0x1150, 2), (0x1160, 4), (0x1174, 0)]),
        );
        push_sequence(
            &mut lines,
            &mut sequence(&[(0x1050, 7), (0x1057, 9), (0x105c, 9), (0x105c, 0)]),
        );
        lines.sort_by_key(|r| (r.addr, !r.end_sequence));
        let line = |addr| line_row_at(&lines, addr).map(|r| r.line);

        assert_eq!(line(0x105b), Some(9), "main's last byte keeps its line");
        assert_eq!(line(0x105c), None, "just past the end_sequence row");
        assert_eq!(line(0x1081), None, "_start+0x21");
        assert_eq!(line(0x1150), Some(2));
        assert_eq!(line(0x1173), Some(4));
        assert_eq!(line(0x1174), None);

        // A sequence that starts where another ends gets its own line there.
        let mut lines = Vec::new();
        push_sequence(
            &mut lines,
            &mut sequence(&[(0x100, 1), (0x110, 2), (0x110, 0)]),
        );
        push_sequence(&mut lines, &mut sequence(&[(0x110, 5), (0x120, 0)]));
        lines.sort_by_key(|r| (r.addr, !r.end_sequence));
        assert_eq!(line_row_at(&lines, 0x110).map(|r| r.line), Some(5));
        assert_eq!(line_row_at(&lines, 0x10f).map(|r| r.line), Some(1));
    }

    #[test]
    fn undecompressable_line_table_is_kept_as_the_dwarf_error() {
        let data = elf_with_compressed_section(".debug_line", ELFCOMPRESS_ZLIB, 64, b"junk");
        let info = ElfInfo::parse("/t/bad", &data).unwrap();
        assert!(info.line_table().lines.is_empty());
        let problem = info.line_table().dwarf_error.clone().unwrap();
        assert!(!problem.missing);
        assert!(
            problem
                .text
                .contains(".debug_line is compressed with zlib and failed to decompress"),
            "{}",
            problem.text
        );
        let plain = elf_with_compressed_section(".comment", ELFCOMPRESS_ZLIB, 64, b"junk");
        let info = ElfInfo::parse("/t/stripped", &plain).unwrap();
        let problem = info.line_table().dwarf_error.clone().unwrap();
        assert!(problem.missing);
        assert_eq!(
            problem.text,
            "no .debug_line section (stripped or built without -g)"
        );
    }

    #[test]
    fn address_strings_parse() {
        assert_eq!(parse_number("0x10"), Some(16));
        assert_eq!(parse_number("4096"), Some(4096));
        assert_eq!(parse_number("main"), None);
        assert_eq!(
            split_file_line("py/objarray.c:130"),
            Some(("py/objarray.c", 130))
        );
        assert_eq!(split_file_line("std::mem::swap"), None);
        assert_eq!(split_file_line("main"), None);
        assert_eq!(split_offset("leaf+0x10").unwrap(), ("leaf", 16));
        assert_eq!(split_offset("leaf-8").unwrap(), ("leaf", -8));
        assert_eq!(split_offset("leaf").unwrap(), ("leaf", 0));
        assert!(split_offset("+4").is_err());
    }

    #[test]
    fn split_offset_keeps_cpp_operator_names() {
        assert_eq!(split_offset("operator+").unwrap(), ("operator+", 0));
        assert_eq!(
            split_offset("operator+(A const&, A const&)+0x8").unwrap(),
            ("operator+(A const&, A const&)", 8)
        );
        assert_eq!(
            split_offset("ns::V::operator-=(int)").unwrap(),
            ("ns::V::operator-=(int)", 0)
        );
        assert_eq!(
            split_offset("ns::V::operator->()-4").unwrap(),
            ("ns::V::operator->()", -4)
        );
        assert_eq!(split_offset("operator-").unwrap(), ("operator-", 0));
    }

    #[test]
    fn cpp_and_rust_names_demangle() {
        let names = |raw: &str| {
            let s = Sym::new(raw, 0x1000, 8, true);
            (s.name, s.mangled, s.short, s.cpp)
        };
        let poke = "_ZN2ns6Widget4pokeEi";
        assert_eq!(
            names(poke),
            (
                "ns::Widget::poke(int)".to_string(),
                Some(poke.to_string()),
                Some("ns::Widget::poke".to_string()),
                true
            )
        );
        // A const lambda call operator: the short form drops the qualifier.
        let (name, _, short, _) = names("_ZZ4mainENKUliE_clEi");
        assert_eq!(name, "main::{lambda(int)#1}::operator()(int) const");
        assert_eq!(short.as_deref(), Some("main::{lambda(int)#1}::operator()"));
        // A clone keeps its full name but no short one.
        let (name, _, short, _) = names("_ZN2ns1fEi.cold");
        assert_eq!(name, "ns::f(int) [clone .cold]");
        assert_eq!(short, None);
        let (name, mangled, short, cpp) = names("_ZN4core3ptr13drop_in_place17h0123456789abcdefE");
        assert_eq!(name, "core::ptr::drop_in_place");
        assert!(mangled.is_some() && short.is_none() && !cpp);
        assert_eq!(names("main"), ("main".to_string(), None, None, false));
        // Mach-O's extra underscore is not an ELF C++ name.
        assert_eq!(names("__Z1fv").0, "__Z1fv");
        // GCC's ABI tags (#852): a function and globals of tagged types answer to the
        // names the source gives them.
        let (name, _, short, _) = names("_Z4makeB5cxx11v");
        assert_eq!(name, "make[abi:cxx11]()");
        assert_eq!(short.as_deref(), Some("make"));
        let data = |raw: &str| {
            let s = Sym::new(raw, 0x1000, 8, false);
            (s.name, s.short)
        };
        assert_eq!(
            data("_Z5g_strB5cxx11"),
            ("g_str[abi:cxx11]".to_string(), Some("g_str".to_string()))
        );
        assert_eq!(
            data("_ZN3app4nameB5cxx11E"),
            (
                "app::name[abi:cxx11]".to_string(),
                Some("app::name".to_string())
            )
        );
        assert_eq!(data("_ZL7s_local"), ("s_local".to_string(), None));
        assert_eq!(strip_abi_tags("a[abi:x]::b[abi:y]"), "a::b");
        assert_eq!(strip_abi_tags("odd[abi:"), "odd[abi:");
    }

    const CPP_ALIAS_FIXTURE: &str = r#"#include <cstdio>
#include <stdexcept>
namespace ns {
struct Widget {
    int n;
    Widget();
    explicit Widget(int);
    virtual ~Widget();
    int operator()(int) const;
};
__attribute__((noinline)) Widget::Widget() : n(0) {}
__attribute__((noinline)) Widget::Widget(int v) : n(v) {}
__attribute__((noinline)) Widget::~Widget() { std::puts("bye"); }
__attribute__((noinline)) int Widget::operator()(int x) const { return n + x; }
__attribute__((noinline)) int checked(int x) {
    if (__builtin_expect(x < 0, 0)) {
        std::fprintf(stderr, "negative %d\n", x);
        throw std::runtime_error("neg");
    }
    return x * 2;
}
}
int main(int argc, char **) {
    ns::Widget w(argc), u;
    ns::Widget *heap = new ns::Widget(3);
    delete heap;
    return w(1) + u.n + ns::checked(argc);
}
"#;

    /// Needs g++ (run inside the Docker test container).
    #[test]
    fn cpp_ctor_aliases_dtor_variants_and_clones_resolve() {
        let dir = crate::review::test_support::scratch("cpp-aliases");
        fs::write(dir.join("a.cpp"), CPP_ALIAS_FIXTURE).unwrap();
        for opt in ["-O0", "-O2"] {
            let out = dir.join(format!("a{opt}"));
            let status = std::process::Command::new("g++")
                .args([opt, "-g", "-o"])
                .arg(&out)
                .arg("a.cpp")
                .current_dir(&dir)
                .status()
                .expect("g++ available");
            assert!(status.success(), "{opt}: build failed");
            let path = out.to_string_lossy();
            let info = Arc::new(ElfInfo::parse(&path, &fs::read(&out).unwrap()).unwrap());
            let r = Resolver {
                modules: vec![Module {
                    info: info.clone(),
                    bias: Some(0),
                    start: 0,
                    end: u64::MAX,
                    is_main: true,
                }],
                main_missing: None,
                unloadable: Vec::new(),
                perf_map: None,
                executable: None,
            };
            let at = |q: &str| {
                r.resolve_str(q)
                    .unwrap_or_else(|e| panic!("{opt} {q}: {e:#}"))
            };
            // GCC emits C1 (complete) and C2 (base) as aliases: both mangled names resolve.
            assert_eq!(at("_ZN2ns6WidgetC1Ev"), at("_ZN2ns6WidgetC2Ev"), "{opt}");
            assert_eq!(at("_ZN2ns6WidgetC1Ei"), at("_ZN2ns6WidgetC2Ei"), "{opt}");
            assert_eq!(at("_ZN2ns6WidgetD1Ev"), at("_ZN2ns6WidgetD2Ev"), "{opt}");
            assert_eq!(at("ns::Widget::Widget()"), at("_ZN2ns6WidgetC1Ev"), "{opt}");
            assert_ne!(at("_ZN2ns6WidgetD0Ev"), at("_ZN2ns6WidgetD1Ev"), "{opt}");
            // The deleting (D0) and complete (D1) destructor share one signature.
            let err = r.resolve_str("ns::Widget::~Widget()").unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains("is at 2 addresses")
                    && err.contains("_ZN2ns6WidgetD0Ev")
                    && err.contains("_ZN2ns6WidgetD1Ev"),
                "{opt}: {err}"
            );
            let err = format!("{:#}", r.resolve_str("ns::Widget::Widget").unwrap_err());
            assert!(err.contains("is overloaded"), "{opt}: {err}");
            assert_eq!(
                at("ns::Widget::operator()"),
                at("ns::Widget::operator()(int) const"),
                "{opt}"
            );
            // At -O2 the throw path moves to a `.cold` clone, which must not make the
            // short name ambiguous.
            assert_eq!(at("ns::checked"), at("ns::checked(int)"), "{opt}");
            if opt == "-O2" {
                let cold = info
                    .syms
                    .iter()
                    .find(|s| s.name == "ns::checked(int) [clone .cold]")
                    .unwrap_or_else(|| panic!("no .cold clone: {:?}", info.syms));
                assert_eq!(at(&cold.name), at("_ZN2ns7checkedEi.cold"));
                assert_ne!(at(&cold.name), at("ns::checked"));
            }
        }
    }

    /// One translation unit of the file-local fixture: `helper` (anonymous namespace) and
    /// `helper2` (`static`) exist in both, with different bodies so neither is folded.
    fn file_local_unit(tag: &str, k: i32) -> String {
        format!(
            "namespace {{ int helper(int x) {{ return x * {k} + 1; }} }}\n\
             static int helper2(int x) {{ return x - {k}; }}\n\
             int {tag}_entry(int x) {{ return helper(x) + helper2(x); }}\n"
        )
    }

    /// Needs g++ and gcc (run inside the Docker test container).
    #[test]
    fn same_named_file_local_functions_are_ambiguous_and_file_qualified() {
        let dir = crate::review::test_support::scratch("file-local-twins");
        fs::write(dir.join("a.cpp"), file_local_unit("a", 3)).unwrap();
        let main =
            "int a_entry(int);\nint main(int c, char **) { return a_entry(c) + b_entry(c); }\n";
        fs::write(dir.join("b.cpp"), file_local_unit("b", 5) + main).unwrap();
        let twin = |tag: &str, body: &str| {
            format!("static int twin(int x) {{ return {body}; }}\nint {tag}_entry(int x) {{ return twin(x); }}\n")
        };
        fs::write(dir.join("c.c"), twin("c", "x + 7")).unwrap();
        let c_main =
            "int c_entry(int);\nint main(int c, char **v) { return c_entry(c) + d_entry(c); }\n";
        fs::write(dir.join("d.c"), twin("d", "x * 9") + c_main).unwrap();
        let build = |cc: &str, out: &str, srcs: &[&str]| {
            let status = std::process::Command::new(cc)
                .args(["-O0", "-g", "-o", out])
                .args(srcs)
                .current_dir(&dir)
                .status()
                .unwrap_or_else(|e| panic!("{cc}: {e}"));
            assert!(status.success(), "{out}: build failed");
            let path = dir.join(out);
            let info = ElfInfo::parse(&path.to_string_lossy(), &fs::read(&path).unwrap()).unwrap();
            Resolver {
                modules: vec![Module {
                    info: Arc::new(info),
                    bias: Some(0x1000_0000),
                    start: 0,
                    end: u64::MAX,
                    is_main: true,
                }],
                main_missing: None,
                unloadable: Vec::new(),
                perf_map: None,
                executable: None,
            }
        };
        let cpp = build("g++", "twins", &["a.cpp", "b.cpp"]);
        let file_of = |r: &Resolver, addr: u64| {
            let loc = r.locate(addr).unwrap();
            basename(loc.file.as_deref().unwrap()).to_string()
        };
        let ambiguous = |r: &Resolver, q: &str| {
            let err = format!("{:#}", r.resolve_str(q).unwrap_err());
            assert!(err.contains("is at 2 addresses"), "{q}: {err}");
            err
        };
        for q in [
            "(anonymous namespace)::helper(int)",
            "(anonymous namespace)::helper",
            "_ZN12_GLOBAL__N_16helperEi",
            "helper2(int)",
            "helper2",
            "_ZL7helper2i",
        ] {
            let err = ambiguous(&cpp, q);
            // Both copies share the mangled name, so it cannot pick one.
            assert!(!err.contains("mangled name"), "{q}: {err}");
            assert!(
                err.contains("/a.cpp:") && err.contains("/b.cpp:"),
                "{q}: {err}"
            );
            assert!(err.contains(&format!("a.cpp:{q}")), "{q}: {err}");
            assert!(err.contains("0x1000"), "{q}: runtime addresses: {err}");
        }
        for q in [
            "(anonymous namespace)::helper(int)",
            "_ZL7helper2i",
            "helper2",
        ] {
            let at = |file: &str| {
                let fq = format!("{file}:{q}");
                cpp.resolve_str(&fq)
                    .unwrap_or_else(|e| panic!("{fq}: {e:#}"))
            };
            let (a, b) = (at("a.cpp"), at("b.cpp"));
            assert_ne!(a, b, "{q}");
            assert_eq!(file_of(&cpp, a), "a.cpp", "{q}");
            assert_eq!(file_of(&cpp, b), "b.cpp", "{q}");
            assert_eq!(at("./b.cpp"), b, "{q}");
            let plus = format!("b.cpp:{q}+0x4");
            assert_eq!(cpp.resolve_str(&plus).unwrap(), b + 4, "{plus}");
        }
        let main_addr = cpp.resolve_str("main").unwrap();
        assert_eq!(cpp.resolve_str("b.cpp:main").unwrap(), main_addr);
        let err = format!("{:#}", cpp.resolve_str("e.cpp:helper2").unwrap_err());
        assert!(
            err.contains("unknown symbol `e.cpp:helper2`: no source file e.cpp"),
            "{err}"
        );
        let err = format!("{:#}", cpp.resolve_str("a.cpp:b_entry").unwrap_err());
        assert!(err.contains("no symbol `b_entry` starts in a.cpp"), "{err}");

        let c = build("gcc", "ctwins", &["c.c", "d.c"]);
        let err = ambiguous(&c, "twin");
        assert!(err.contains("/c.c:1)") && err.contains("/d.c:1)"), "{err}");
        assert_eq!(file_of(&c, c.resolve_str("c.c:twin").unwrap()), "c.c");
        assert_eq!(file_of(&c, c.resolve_str("d.c:twin").unwrap()), "d.c");
    }

    /// Runs `cc args` in `dir` (the compilers are in the Docker test container).
    fn compile(dir: &Path, cc: &str, args: &[&str]) {
        let status = std::process::Command::new(cc)
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap_or_else(|e| panic!("{cc}: {e}"));
        assert!(status.success(), "{cc} {args:?}: build failed");
    }

    /// Each of `flags` with g++, then with clang++ when it is installed (the CI image has
    /// clang 14; the local test image may not).
    fn cxx_runs<'a>(flags: &[&'a [&'a str]]) -> Vec<(&'static str, &'a [&'a str])> {
        let clang = std::process::Command::new("clang++")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        let mut runs: Vec<_> = flags.iter().map(|f| ("g++", *f)).collect();
        if clang {
            runs.extend(flags.iter().map(|f| ("clang++", *f)));
        }
        runs
    }

    /// A resolver over `files` (path in `dir`, bias), the first the main program. Each
    /// module spans 256 MiB from its bias.
    fn resolver_over(dir: &Path, files: &[(&str, u64)]) -> Resolver {
        let modules = files
            .iter()
            .enumerate()
            .map(|(k, &(file, bias))| {
                let path = dir.join(file);
                let info = ElfInfo::parse(&path.to_string_lossy(), &fs::read(&path).unwrap());
                Module {
                    info: Arc::new(info.unwrap()),
                    bias: Some(bias),
                    start: bias,
                    end: bias + 0x1000_0000,
                    is_main: k == 0,
                }
            })
            .collect();
        Resolver {
            modules,
            main_missing: None,
            unloadable: Vec::new(),
            perf_map: None,
            executable: None,
        }
    }

    fn source_of(r: &Resolver, addr: u64) -> String {
        let loc = r.locate(addr).unwrap();
        basename(loc.file.as_deref().unwrap()).to_string()
    }

    #[test]
    fn a_source_file_named_with_a_colon_qualifies_its_symbols() {
        let dir = crate::review::test_support::scratch("colon-file");
        fs::write(
            dir.join("we:ird.cpp"),
            "static int weird(int x) { return x + 1; }\nint w_entry(int x) { return weird(x); }\n",
        )
        .unwrap();
        fs::write(
            dir.join("main.cpp"),
            "static int weird(int x) { return x * 2; }\nint w_entry(int);\n\
             int main(int c, char **) { return w_entry(c) + weird(c); }\n",
        )
        .unwrap();
        compile(
            &dir,
            "g++",
            &["-O0", "-g", "-o", "weird", "we:ird.cpp", "main.cpp"],
        );
        let r = resolver_over(&dir, &[("weird", 0x1000_0000)]);
        let weird = r
            .resolve_str("./we:ird.cpp:weird")
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(source_of(&r, weird), "we:ird.cpp");
        assert_eq!(r.resolve_str("we:ird.cpp:weird+0x1").unwrap(), weird + 1);
        let other = r.resolve_str("main.cpp:weird").unwrap();
        assert_ne!(other, weird);
        assert_eq!(source_of(&r, other), "main.cpp");
        let err = format!("{:#}", r.resolve_str("./no:such.cpp:weird").unwrap_err());
        assert!(
            err.contains(
                "unknown symbol `./no:such.cpp:weird`: no source file ./no:such.cpp or ./no "
            ),
            "{err}"
        );
    }

    #[test]
    fn a_module_filter_is_named_in_unknown_file_and_symbol_errors() {
        let dir = crate::review::test_support::scratch("module-filter");
        fs::write(
            dir.join("we:ird.cpp"),
            "static int weird(int x) { return x + 1; }\nint w_entry(int x) { return weird(x); }\n",
        )
        .unwrap();
        fs::write(
            dir.join("main.cpp"),
            "int main(int c, char **) { return c - 1; }\n",
        )
        .unwrap();
        compile(&dir, "g++", &["-O0", "-g", "-o", "main", "main.cpp"]);
        compile(
            &dir,
            "g++",
            &[
                "-O0",
                "-g",
                "-shared",
                "-fPIC",
                "-o",
                "libwe.so",
                "we:ird.cpp",
            ],
        );
        let r = resolver_over(&dir, &[("main", 0x1000_0000), ("libwe.so", 0x7000_0000)]);
        assert!(r.resolve_str("libwe.so!we:ird.cpp:weird").is_ok());
        let err = |q: &str| format!("{:#}", r.resolve_str(q).unwrap_err());

        let e = err("libwe.so!main.cpp:weird");
        assert!(
            e.contains("no source file main.cpp in the DWARF line tables of libwe.so")
                && e.contains("other modules have it: main"),
            "{e}"
        );
        assert!(!e.contains("of the loaded modules"), "{e}");
        let e = err("libwe.so!we:ird.cpp:nothing");
        assert!(
            e.contains(
                "no symbol `nothing` starts in we:ird.cpp (by the DWARF line tables of libwe.so)"
            ),
            "{e}"
        );
        let e = err("libwe.so!nothing");
        assert!(e.contains("unknown symbol `nothing` in libwe.so"), "{e}");
        for q in ["nolib.so!we:ird.cpp:weird", "nolib.so!main"] {
            let e = err(q);
            assert!(e.contains("module nolib.so is not loaded"), "{q}: {e}");
            assert!(!e.contains("source file"), "{q}: {e}");
        }
        // A module that is mapped but whose ELF failed to load is no "not loaded" module.
        let mut r = r;
        r.unloadable
            .push(("/x/libbad.so".into(), "not an ELF file".into()));
        let e = format!("{:#}", r.resolve_str("libbad.so!main").unwrap_err());
        assert!(
            e.contains(
                "module libbad.so is mapped (/x/libbad.so) but its symbols could not be \
                 loaded: not an ELF file"
            ),
            "{e}"
        );
    }

    #[test]
    fn capped_lists_name_the_first_items_and_count_the_rest() {
        let items: Vec<String> = (0..11).map(|i| format!("m{i}")).collect();
        assert_eq!(capped_list(&items[..2], ", "), "m0, m1");
        assert_eq!(
            capped_list(&items[..MAX_LISTED], "; "),
            "m0; m1; m2; m3; m4; m5; m6; m7"
        );
        assert_eq!(
            capped_list(&items, ", "),
            "m0, m1, m2, m3, m4, m5, m6, m7, and 3 more"
        );
    }

    /// Needs gcc. The program and `libmany.so` each hold ten `static twin`, and ten more
    /// libraries one each.
    #[test]
    fn ambiguity_errors_cap_the_copies_and_modules_they_list() {
        let dir = crate::review::test_support::scratch("many-twins");
        let mut units = Vec::new();
        for k in 0..10 {
            let unit = format!("u{k}.c");
            fs::write(
                dir.join(&unit),
                format!(
                    "static int twin(int x) {{ return x + {k}; }}\n\
                     int e{k}(int x) {{ return twin(x); }}\n"
                ),
            )
            .unwrap();
            units.push(unit);
        }
        let calls: String = (0..10).map(|k| format!(" + e{k}(c)")).collect();
        let decls: String = (0..10).map(|k| format!("int e{k}(int);\n")).collect();
        fs::write(
            dir.join("main.c"),
            format!("{decls}int main(int c, char **v) {{ return 0{calls}; }}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("t.c"),
            "static int twin(int x) { return x - 3; }\nint t_entry(int x) { return twin(x); }\n",
        )
        .unwrap();
        let units: Vec<&str> = units.iter().map(String::as_str).collect();
        let main_args = [&["-O0", "-g", "-o", "many", "main.c"][..], &units].concat();
        compile(&dir, "gcc", &main_args);
        let shared = ["-O0", "-g", "-shared", "-fPIC", "-o"];
        compile(
            &dir,
            "gcc",
            &[&shared[..], &["libmany.so"], &units].concat(),
        );
        let libs: Vec<String> = (0..10).map(|k| format!("libt{k}.so")).collect();
        let mut files = vec![("many", 0x1000_0000), ("libmany.so", 0x2000_0000)];
        for (k, lib) in libs.iter().enumerate() {
            compile(&dir, "gcc", &[&shared[..], &[lib.as_str(), "t.c"]].concat());
            files.push((lib.as_str(), 0x3000_0000 + k as u64 * 0x1000_0000));
        }
        let r = resolver_over(&dir, &files);
        let err = format!("{:#}", r.resolve_str("twin").unwrap_err());
        let (own, others) = err.split_once("; other modules define it too: ").unwrap();
        assert!(own.starts_with("twin is at 10 addresses: "), "{err}");
        assert_eq!(own.matches(" twin (").count(), MAX_LISTED, "{err}");
        assert!(own.contains(", and 2 more; pass"), "{err}");
        let modules: Vec<&str> = others.split("; ").collect();
        assert_eq!(modules.len(), MAX_LISTED + 1, "{err}");
        assert_eq!(modules[MAX_LISTED], "and 3 more", "{err}");
        assert!(modules[0].starts_with("libmany.so!twin at "), "{err}");
        assert_eq!(modules[0].matches(" twin (").count(), MAX_LISTED, "{err}");
        assert!(modules[0].ends_with(", and 2 more"), "{err}");
        assert!(modules[1].starts_with("libt0.so!twin at "), "{err}");
        assert!(err.len() < 2000, "{} bytes: {err}", err.len());
    }

    /// Needs g++ with GNU gold, whose `--icf=all` folds the two identical `same`.
    #[test]
    fn icf_folded_copies_match_every_file_that_defines_them() {
        let dir = crate::review::test_support::scratch("icf-folded");
        let same = "static int same(int x) { return x * 3 + 1; }\n";
        fs::write(
            dir.join("a.cpp"),
            format!("{same}int a_entry(int x) {{ return same(x) + 1; }}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("b.cpp"),
            format!(
                "{same}int a_entry(int);\nint b_entry(int x) {{ return same(x) * 2; }}\n\
                 int main(int c, char **) {{ return a_entry(c) + b_entry(c); }}\n"
            ),
        )
        .unwrap();
        compile(
            &dir,
            "g++",
            &[
                "-O0",
                "-g",
                "-ffunction-sections",
                "-fuse-ld=gold",
                "-Wl,--icf=all",
                "-o",
                "icf",
                "a.cpp",
                "b.cpp",
            ],
        );
        let r = resolver_over(&dir, &[("icf", 0x1000_0000)]);
        let folded = r.resolve_str("same").unwrap_or_else(|e| panic!("{e:#}"));
        for q in ["a.cpp:same", "b.cpp:same", "a.cpp:_ZL4samei"] {
            let at = r.resolve_str(q).unwrap_or_else(|e| panic!("{q}: {e:#}"));
            assert_eq!(at, folded, "{q}");
        }
        assert_ne!(r.resolve_str("a.cpp:a_entry").unwrap(), folded);
        let err = format!("{:#}", r.resolve_str("a.cpp:b_entry").unwrap_err());
        assert!(err.contains("no symbol `b_entry` starts in a.cpp"), "{err}");
    }

    /// Needs gcc. The program has two `static twin` and one global `solo`; the library has
    /// one of each.
    #[test]
    fn an_ambiguous_name_lists_the_copies_of_other_modules() {
        let dir = crate::review::test_support::scratch("cross-module-twins");
        fs::write(
            dir.join("c.c"),
            "static int twin(int x) { return x + 7; }\nint c_entry(int x) { return twin(x); }\n",
        )
        .unwrap();
        fs::write(
            dir.join("d.c"),
            "static int twin(int x) { return x * 9; }\nint c_entry(int);\n\
             int solo(int x) { return x - 1; }\n\
             int main(int c, char **v) { return c_entry(c) + twin(c) + solo(c); }\n",
        )
        .unwrap();
        fs::write(
            dir.join("tw.c"),
            "static int twin(int x) { return x - 3; }\nint solo(int x) { return x + 4; }\n\
             int tw_entry(int x) { return twin(x) + solo(x); }\n",
        )
        .unwrap();
        compile(&dir, "gcc", &["-O0", "-g", "-o", "ctw", "c.c", "d.c"]);
        compile(
            &dir,
            "gcc",
            &["-O0", "-g", "-shared", "-fPIC", "-o", "libtw.so", "tw.c"],
        );
        let r = resolver_over(&dir, &[("ctw", 0x1000_0000), ("libtw.so", 0x7000_0000)]);
        let in_lib = r.resolve_str("libtw.so!twin").unwrap();
        assert_eq!(source_of(&r, in_lib), "tw.c");
        let err = format!("{:#}", r.resolve_str("twin").unwrap_err());
        assert!(
            err.contains("twin is at 2 addresses")
                && err.contains("/c.c:1)")
                && err.contains("/d.c:1)"),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                "other modules define it too: libtw.so!twin at 0x{in_lib:x} twin ("
            )) && err.contains("/tw.c:1)"),
            "{err}"
        );
        let err = format!("{:#}", r.resolve_str("ctw!twin").unwrap_err());
        assert!(!err.contains("other modules"), "{err}");
        // A name the program defines once is the program's, as the dynamic linker binds it.
        let solo = r.resolve_str("solo").unwrap();
        assert_eq!(source_of(&r, solo), "d.c");
        assert_eq!(
            source_of(&r, r.resolve_str("libtw.so!solo").unwrap()),
            "tw.c"
        );
        assert_eq!(r.resolve_str("libtw.so!tw.c:twin").unwrap(), in_lib);
        assert_eq!(source_of(&r, r.resolve_str("c.c:twin").unwrap()), "c.c");
    }

    #[test]
    fn labels_shorten_paths_and_hide_zero_offsets() {
        let loc = Location {
            addr: 0x1000,
            symbol: Some("array_extend_impl".into()),
            offset: 0x55,
            file: Some("/workspace/projects/p/py/objarray.c".into()),
            line: Some(130),
            module: "/x/micropython".into(),
            mangled: None,
        };
        assert_eq!(loc.label(), "array_extend_impl+0x55 (p/py/objarray.c:130)");
        let at_start = Location {
            offset: 0,
            file: None,
            line: None,
            ..loc
        };
        assert_eq!(at_start.label(), "array_extend_impl");
        assert_eq!(
            join_dwarf_path("/src", "py", "objarray.c"),
            "/src/py/objarray.c"
        );
        assert_eq!(
            join_dwarf_path("/src", "/usr/include", "stdio.h"),
            "/usr/include/stdio.h"
        );
        assert_eq!(join_dwarf_path("/src", "", "/abs/x.c"), "/abs/x.c");
    }

    /// Needs gcc (run inside the Docker test container).
    #[test]
    fn plt_stubs_are_named_in_lazy_ibt_and_bind_now_layouts() {
        let dir = crate::review::test_support::scratch("plt-stubs");
        // `puts` is both called and address-taken, so ld routes its call through `.plt.got`.
        let src = "#include <stdio.h>\n#include <sys/wait.h>\n#include <unistd.h>\n\
            int (*volatile take)(const char *);\n\
            int main(void) { pid_t p = fork(); if (!p) _exit(0); waitpid(p, 0, 0);\n\
            take = puts; puts(\"x\"); return take(\"y\") < 0; }\n";
        fs::write(dir.join("p.c"), src).unwrap();
        // Debian's crt objects lack the IBT note, so `-z ibtplt` forces the `.plt.sec` layout.
        let layouts: [(&str, &[&str], &str); 4] = [
            ("lazy", &["-fcf-protection=none"], ".plt"),
            ("ibt", &["-fcf-protection", "-Wl,-z,ibtplt"], ".plt.sec"),
            ("now", &["-fcf-protection=none", "-Wl,-z,now"], ".plt"),
            (
                "ibt-now",
                &["-fcf-protection", "-Wl,-z,ibtplt,-z,now"],
                ".plt.sec",
            ),
        ];
        for (out, flags, stub_section) in layouts {
            let status = std::process::Command::new("gcc")
                .args(["-O0", "-o", out, "p.c"])
                .args(flags)
                .current_dir(&dir)
                .status()
                .expect("gcc available");
            assert!(status.success(), "{out}: build failed");
            let data = fs::read(dir.join(out)).unwrap();
            let file = object::File::parse(&*data).unwrap();
            let range = |name: &str| {
                let s = file
                    .section_by_name(name)
                    .unwrap_or_else(|| panic!("{out}: no {name}"));
                s.address()..s.address() + s.size()
            };
            let (stubs, got) = (range(stub_section), range(".plt.got"));
            let info = ElfInfo::parse(out, &data).unwrap();
            for name in ["fork@plt", "_exit@plt", "waitpid@plt", "puts@plt"] {
                let i = info
                    .find_by_name(name, None, 0)
                    .unwrap()
                    .unwrap_or_else(|| panic!("{out}: no {name}"));
                let stub = &info.syms[i];
                let home = if name == "puts@plt" { &got } else { &stubs };
                assert!(home.contains(&stub.addr), "{out}: {name} {stub:?}");
                let (hit, off) = info.symbol_at(stub.addr + 4).unwrap();
                assert_eq!((hit.name.as_str(), off), (name, 4), "{out}");
            }
            assert!(!info.by_name.contains_key("fork"), "{out}");
            // `.plt` entry 0 is the lazy resolver, not an import.
            if let Some(plt) = file.section_by_name(".plt") {
                let plt0 = info.symbol_at(plt.address());
                assert!(plt0.is_none(), "{out}: {plt0:?}");
            }
        }
    }

    fn perf_entries(text: &str) -> PerfMapEntries {
        let entries = SharedPerfEntries::default();
        entries.add_lines(text.as_bytes(), 0, &PerfMapProgress::default());
        entries.entries.into_inner().unwrap()
    }

    #[test]
    fn perf_map_lines_parse_and_skip_malformed_ones() {
        let e = perf_entries(
            "1000 10 jit_answer\n\
             0x2000 0x8 py::f:/app/x.py\n\
             3000 20 LuaJIT trace 15\n\
             zz 10 bad_start\n\
             4000 0 empty\n\
             5000 10\n\
             6000 -1 negative\n\
             ffffffffffffffff 2 wraps\n\
             7000 10 a\u{7}bell\n\
             8000 10 ad\u{202e}min\u{200b}_x\n\
             9000 10 \u{feff}\n",
        );
        assert_eq!(e.at(0x1000), Some((0x1000, 0x1010, "jit_answer")));
        assert_eq!(e.at(0x100f).map(|r| r.2), Some("jit_answer"));
        assert_eq!(e.at(0x1010), None);
        assert_eq!(e.at(0x2004).map(|r| r.2), Some("py::f:/app/x.py"));
        assert_eq!(e.at(0x3001).map(|r| r.2), Some("LuaJIT trace 15"));
        assert_eq!(e.at(0x7000).map(|r| r.2), Some("a?bell"));
        assert_eq!(e.at(0x8000).map(|r| r.2), Some("admin_x"));
        assert_eq!(
            e.at(0x9000),
            None,
            "a name of format characters only is empty"
        );
        assert_eq!(e.by_start.len(), 5, "{e:?}");
        let long = perf_entries(&format!("1000 1 {}\n", "n".repeat(5000)));
        assert_eq!(long.at(0x1000).unwrap().2.len(), MAX_PERF_NAME_CHARS);
    }

    #[test]
    fn later_perf_map_entries_replace_the_ranges_they_overlap() {
        let e = perf_entries(
            "1000 100 old_a\n1100 100 old_b\n1300 10 keep\n10f0 20 new\n1000 8 newest\n",
        );
        assert_eq!(e.at(0x1000).map(|r| r.2), Some("newest"));
        assert_eq!(e.at(0x1010), None, "old_a was replaced: {e:?}");
        assert_eq!(e.at(0x1100).map(|r| r.2), Some("new"));
        assert_eq!(e.at(0x1150), None, "old_b was replaced: {e:?}");
        assert_eq!(e.at(0x1305).map(|r| r.2), Some("keep"));
        assert_eq!(e.start_of("new"), Some(0x10f0));
    }

    #[test]
    fn a_repeated_perf_map_name_resolves_to_its_latest_entry() {
        let e = perf_entries("5000 10 trace\n1000 10 trace\n9000 10 other\n");
        assert_eq!(e.start_of("trace"), Some(0x1000));
        let e = perf_entries("1000 10 trace\n5000 10 trace\n");
        assert_eq!(e.start_of("trace"), Some(0x5000));
    }

    #[test]
    fn a_reader_panic_mid_batch_never_blocks_later_lookups() {
        let shared = Arc::new(SharedPerfEntries::default());
        // A lookup holds the entries as the read starts, so releasing them gives the read
        // the next turn (`ADDING_DUE`); the read panics in that turn, holding the lock.
        let held = shared.lock();
        let reader = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                PANIC_IN_PERF_MAP_BATCH.set(true);
                shared.add_lines(b"1000 10 first\n", 0, &PerfMapProgress::default())
            })
        };
        while shared.adding.load(Ordering::SeqCst) != ADDING {
            std::thread::yield_now();
        }
        drop(held);
        assert!(reader.join().is_err(), "the reader did not panic");
        assert!(shared.entries.is_poisoned());

        let (tx, rx) = std::sync::mpsc::channel();
        let lookup = shared.clone();
        std::thread::spawn(move || {
            let found = lookup.lock().at(0x1000).map(|r| r.2.to_string());
            let _ = tx.send(found);
        });
        let found = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a lookup after a reader panic never got the entries");
        assert_eq!(found.as_deref(), Some("first"));
        assert_eq!(shared.adding.load(Ordering::SeqCst), ADDING_NONE);
    }

    thread_local! {
        /// Run once, on this thread, after a perf map read parses a chunk and before it
        /// checks the file again.
        pub(super) static AFTER_PERF_MAP_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
        /// A perf map batch added on this thread panics while it holds the entries.
        pub(super) static PANIC_IN_PERF_MAP_BATCH: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// The perf map tests all use this process's `/tmp/perf-<pid>.map`.
    static PERF_MAP_FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Writes `text` over `path` in place (same inode), as `jcmd Compiler.perfmap` does.
    fn rewrite_in_place(path: &str, text: &str) {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .unwrap();
        std::io::Write::write_all(&mut f, text.as_bytes()).unwrap();
    }

    fn perf_names(map: &PerfMap) -> Vec<String> {
        let entries = map.entries();
        entries.by_start.values().map(|e| e.name.clone()).collect()
    }

    /// `pid`'s perf map once no background read is parsing it.
    fn settled_perf_map(cache: &mut SymbolCache, pid: i32) -> PerfMap {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let map = cache.perf_map(pid, pid).expect("perf map read");
            if map.reading_to.is_none() {
                return map;
            }
            assert!(std::time::Instant::now() < deadline, "perf map never read");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// `n` perf map lines of one length, `START 30 NAME_0000042`, from `base` 0x40 apart.
    fn perf_lines(base: u64, n: u64, name: &str) -> String {
        (0..n)
            .map(|i| format!("{:x} 30 {name}_{i:07}\n", base + i * 0x40))
            .collect()
    }

    /// A resolver with no modules over `map`.
    fn perf_map_resolver(map: PerfMap) -> Resolver {
        Resolver {
            modules: Vec::new(),
            main_missing: None,
            unloadable: Vec::new(),
            perf_map: Some(map),
            executable: None,
        }
    }

    #[test]
    fn a_large_perf_map_backlog_is_parsed_off_the_stop_path() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        let text = perf_lines(0x7f00_0000_0000, 20_000, "jit_fn");
        assert!(text.len() as u64 > PERF_MAP_INLINE_BYTES);
        assert!((text.len() as u64) < MAX_PERF_MAP_READ);
        fs::write(&path, &text).unwrap();
        let mut cache = SymbolCache::default();

        // The stop that finds the backlog leaves it to a background read.
        let first = cache.perf_map(pid, pid).unwrap();
        assert_eq!(first.reading_to, Some(text.len() as u64));
        let r = perf_map_resolver(first);
        let err = format!("{:#}", r.resolve_str("perf-map!absent").unwrap_err());
        assert!(
            err.contains(&format!(
                "no perf map entry `absent` in /tmp/perf-<pid>.map ({path} is still being read: "
            )) && err.contains(&format!(
                " of {} bytes parsed, so names may be missing; retry shortly)",
                text.len()
            )),
            "{err}"
        );
        assert_eq!(r.perf_map_summary().unwrap()["reading"], true);
        assert!(r.perf_map_reading().is_some());

        let done = settled_perf_map(&mut cache, pid);
        assert_eq!(done.bytes, text.len() as u64);
        assert_eq!(done.entries().by_start.len(), 20_000);
        let r = perf_map_resolver(done);
        assert_eq!(
            r.resolve_str("perf-map!jit_fn_0019999").unwrap(),
            0x7f00_0000_0000 + 19_999 * 0x40
        );
        assert_eq!(r.perf_map_summary().unwrap()["reading"], false);
        assert!(r.perf_map_reading().is_none());
        let err = format!("{:#}", r.resolve_str("perf-map!nothing").unwrap_err());
        assert!(!err.contains("still being read"), "{err}");

        // A small append is parsed at the stop itself.
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, b"1000 10 appended\n").unwrap();
        drop(f);
        let map = cache.perf_map(pid, pid).unwrap();
        assert!(map.reading_to.is_none());
        assert_eq!(map.entries().at(0x1000).map(|r| r.2), Some("appended"));

        // A rewrite in place at the same size is noticed and read again in the background.
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        let rewritten = text.replace("jit_fn", "new_fn") + "1000 10 appended\n";
        rewrite_in_place(&path, &rewritten);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written + std::time::Duration::from_secs(1))
            .unwrap();
        let map = settled_perf_map(&mut cache, pid);
        assert_eq!(
            map.entries().at(0x7f00_0000_0000).map(|r| r.2),
            Some("new_fn_0000000")
        );
        assert_eq!(map.entries().by_start.len(), 20_001);

        // A file replaced while it is read is read again from the start.
        fs::remove_file(&path).unwrap();
        fs::write(&path, &text).unwrap();
        assert!(cache.perf_map(pid, pid).unwrap().reading_to.is_some());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "2000 10 replaced\n").unwrap();
        let map = settled_perf_map(&mut cache, pid);
        assert_eq!(perf_names(&map), ["replaced"]);
        cache.forget_process(pid);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_perf_map_rewritten_during_a_read_at_the_stop_is_no_definite_miss() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        let text = perf_lines(0x7f00_0000_0000, 100, "jit_fn");
        assert!(text.len() as u64 <= PERF_MAP_INLINE_BYTES);
        fs::write(&path, &text).unwrap();
        let mut cache = SymbolCache::default();

        // Rewritten in place between parsing the file and checking it again.
        let (hook_path, rewritten) = (path.clone(), perf_lines(0x7e00_0000_0000, 100, "new_fn"));
        AFTER_PERF_MAP_READ.set(Some(Box::new(move || {
            rewrite_in_place(&hook_path, &rewritten)
        })));
        let map = cache.perf_map(pid, pid).unwrap();
        assert!(
            AFTER_PERF_MAP_READ.take().is_none(),
            "the read is not inline"
        );
        assert_eq!(map.bytes, 0);
        assert!(map.entries().by_start.is_empty());
        assert_eq!(map.reading_to, Some(text.len() as u64));
        let r = perf_map_resolver(map);
        let err = format!(
            "{:#}",
            r.resolve_str("perf-map!new_fn_0000000").unwrap_err()
        );
        assert!(
            err.contains(&format!(
                "({path} is still being read: 0 of {} bytes parsed, so names may be missing; \
                 retry shortly)",
                text.len()
            )),
            "{err}"
        );
        assert_eq!(r.perf_map_summary().unwrap()["reading"], true);

        // The next stop reads the rewritten file.
        let map = settled_perf_map(&mut cache, pid);
        assert_eq!(
            map.entries().at(0x7e00_0000_0000).map(|r| r.2),
            Some("new_fn_0000000")
        );
        assert_eq!(map.entries().by_start.len(), 100);
        cache.forget_process(pid);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn perf_map_reads_stop_resume_and_notice_rewrites_between_reads() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        let base = 0x7f00_0000_0000;
        fs::write(&path, perf_lines(base, 5000, "first")).unwrap();
        let stamp_of = |path: &str| -> (Stamp, u64) {
            let meta = fs::metadata(path).unwrap();
            ((meta.len(), meta.modified().ok()), meta.ino())
        };
        let (stamp, ino) = stamp_of(&path);
        let mut file = fs::File::open(&path).unwrap();
        let mut state = PerfMapFile {
            ino,
            ..PerfMapFile::default()
        };
        assert!(state.still_holds_what_was_read(&mut file));
        assert_eq!(state.prefix.len(), PERF_MAP_PREFIX);

        // Told to stop, a read parses nothing and leaves the stamp unset to resume.
        let stopped = PerfMapProgress::default();
        stopped.stop.store(true, Ordering::Relaxed);
        assert!(state.read_up_to(&mut file, stamp.0, stamp, &stopped));
        assert_eq!((state.read_to, state.stamp), (0, None));
        let progress = PerfMapProgress::default();
        assert!(state.read_up_to(&mut file, stamp.0, stamp, &progress));
        assert_eq!((state.read_to, state.stamp), (stamp.0, Some(stamp)));
        assert_eq!(progress.read_to.load(Ordering::Relaxed), stamp.0);
        assert_eq!(state.entries.lock().by_start.len(), 5000);

        // An append continues the read.
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, perf_lines(base + 0x100_0000, 10, "more").as_bytes())
            .unwrap();
        drop(f);
        let (stamp, _) = stamp_of(&path);
        assert!(state.read_up_to(&mut file, stamp.0, stamp, &progress));
        assert_eq!(state.entries.lock().by_start.len(), 5010);

        // A longer rewrite in place that keeps the first lines is no append.
        let rewritten = perf_lines(base, 20, "first") + &perf_lines(base + 20 * 0x40, 6000, "new");
        rewrite_in_place(&path, &rewritten);
        let (stamp, _) = stamp_of(&path);
        assert!(!state.read_up_to(&mut file, stamp.0, stamp, &progress));
        fs::remove_file(&path).unwrap();
    }

    /// `n` lines named `old`, read in the background until `bytes` passes `at`, then
    /// rewritten in place (same inode, longer) as `text`; returns the settled map.
    fn rewrite_during_background_read(n: u64, at: u64, text: impl Fn() -> String) -> PerfMap {
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        fs::write(&path, perf_lines(0x7f00_0000_0000, n, "old")).unwrap();
        let mut cache = SymbolCache::default();
        loop {
            let map = cache.perf_map(pid, pid).unwrap();
            if map.bytes >= at || map.reading_to.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        rewrite_in_place(&path, &text());
        let map = settled_perf_map(&mut cache, pid);
        cache.forget_process(pid);
        fs::remove_file(&path).unwrap();
        map
    }

    fn names_starting(map: &PerfMap, prefix: &str, from: u64) -> usize {
        let entries = map.entries();
        entries
            .by_start
            .range(from..)
            .filter(|(_, e)| e.name.starts_with(prefix))
            .count()
    }

    #[test]
    fn perf_map_rewritten_in_place_during_its_first_background_read_is_read_again() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let base = 0x7f00_0000_0000;
        let map = rewrite_during_background_read(750_000, 0, || perf_lines(base, 751_000, "new"));
        assert_eq!(names_starting(&map, "old_", 0), 0);
        assert_eq!(map.entries().at(base).map(|r| r.2), Some("new_0000000"));
        assert_eq!(map.entries().by_start.len(), 751_000);
    }

    #[test]
    fn perf_map_rewritten_in_place_late_in_a_background_read_is_read_again() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let base = 0x7f00_0000_0000;
        let map = rewrite_during_background_read(750_000, MAX_PERF_MAP_READ - 64, || {
            perf_lines(base, 751_000, "new")
        });
        assert_eq!(names_starting(&map, "old_", 0), 0);
        assert_eq!(map.entries().at(base).map(|r| r.2), Some("new_0000000"));
    }

    #[test]
    fn perf_map_rewritten_keeping_its_first_lines_late_in_a_read_is_read_again() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let base = 0x7f00_0000_0000;
        let map = rewrite_during_background_read(750_000, MAX_PERF_MAP_READ - 64, || {
            perf_lines(base, 20, "old") + &perf_lines(base + 20 * 0x40, 751_000, "new")
        });
        assert_eq!(names_starting(&map, "old_", base + 20 * 0x40), 0);
        assert_eq!(
            map.entries().at(base + 20 * 0x40).map(|r| r.2),
            Some("new_0000000")
        );
    }

    #[test]
    fn perf_map_file_is_read_incrementally_and_waits_for_a_partial_line() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        fs::write(&path, "1000 10 first\n2000 10 sec").unwrap();
        let mut cache = SymbolCache::default();
        let map = cache.perf_map(pid, pid).expect("perf map read");
        assert_eq!(map.path, path);
        assert_eq!(map.entries().by_start.len(), 1);
        assert_eq!(map.bytes, "1000 10 first\n".len() as u64);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, b"ond\n").unwrap();
        drop(f);
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(map.entries().at(0x2000).map(|r| r.2), Some("second"));
        fs::remove_file(&path).unwrap();
        fs::write(&path, "3000 10 rewritten\n").unwrap();
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(perf_names(&map), ["rewritten"]);
        assert_eq!(map.entries().at(0x3000).map(|r| r.2), Some("rewritten"));

        // Rewritten in place and longer than what was read: a new first line...
        rewrite_in_place(&path, "4000 10 fresh_a\n5000 10 fresh_b_long_name\n");
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(perf_names(&map), ["fresh_a", "fresh_b_long_name"]);
        // ...and the same first line with a different second one.
        rewrite_in_place(&path, "4000 10 fresh_a\n6000 10 other_one_xx\n7000 1 x\n");
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(perf_names(&map), ["fresh_a", "other_one_xx", "x"]);
        assert!(!map.truncated);
        cache.forget_process(pid);
        assert!(cache.perf_maps.is_empty());

        fs::remove_file(&path).unwrap();
        assert!(cache.perf_map(pid, pid).is_none());
    }

    #[test]
    fn perf_map_rewrite_keeping_the_first_bytes_and_line_ends_is_reread() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        let lead: String = (0..20)
            .map(|i| format!("{:x} 4 stub_entry_number_{i:02}\n", 0x10000 + i * 0x10))
            .collect();
        assert!(lead.len() > PERF_MAP_PREFIX);
        fs::write(&path, format!("{lead}9000 10 old_name_one\n")).unwrap();
        let mut cache = SymbolCache::default();
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(map.entries().at(0x9000).map(|r| r.2), Some("old_name_one"));
        // Same first 256 bytes, and a newline where the last read stopped.
        rewrite_in_place(
            &path,
            &format!("{lead}9000 10 new_name_two\na000 10 appended\n"),
        );
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(map.entries().at(0x9000).map(|r| r.2), Some("new_name_two"));
        assert_eq!(map.entries().at(0xa000).map(|r| r.2), Some("appended"));
        assert_eq!(perf_names(&map).len(), 22, "{:?}", perf_names(&map));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn perf_map_rewrite_of_the_middle_at_the_same_length_is_reread() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        let lines = |base: u64, n: u64| -> String {
            (0..n)
                .map(|i| format!("{:x} 4 entry_number_{i:03}\n", base + i * 0x10))
                .collect()
        };
        let lead = lines(0x10000, 20);
        let trail = lines(0x20000, 200);
        assert!(lead.len() > PERF_MAP_PREFIX && trail.len() > PERF_MAP_TAIL);
        let text = |middle: &str| format!("{lead}9000 10 {middle}\n{trail}");
        fs::write(&path, text("old_name_one")).unwrap();
        let mut cache = SymbolCache::default();
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(map.entries().at(0x9000).map(|r| r.2), Some("old_name_one"));
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        // Same length, same first and last bytes; only the mtime tells.
        rewrite_in_place(&path, &text("new_name_two"));
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written + std::time::Duration::from_secs(1))
            .unwrap();
        let map = cache.perf_map(pid, pid).unwrap();
        assert_eq!(map.entries().at(0x9000).map(|r| r.2), Some("new_name_two"));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn perf_map_prefix_without_a_newline_is_consumed_once() {
        let _file = PERF_MAP_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let pid = std::process::id() as i32;
        let path = format!("/tmp/perf-{pid}.map");
        fs::write(&path, vec![b'x'; MAX_PERF_MAP_READ as usize]).unwrap();
        let mut cache = SymbolCache::default();
        let first = settled_perf_map(&mut cache, pid);
        assert_eq!(first.bytes, MAX_PERF_MAP_READ);
        assert!(first.entries().by_start.is_empty());
        // The capped read is remembered: nothing is read or parsed again.
        let second = cache.perf_map(pid, pid).unwrap();
        assert_eq!(second.bytes, MAX_PERF_MAP_READ);
        assert!(
            Arc::ptr_eq(&first.entries, &second.entries),
            "the 8 MiB prefix was parsed again"
        );
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, b"\n1000 10 after_cap\n").unwrap();
        drop(f);
        let third = cache.perf_map(pid, pid).unwrap();
        assert_eq!(perf_names(&third), ["after_cap"]);
        fs::remove_file(&path).unwrap();
    }

    fn indexes_of(path: &str) -> Vec<(DwarfFileId, Arc<DefinitionIndex>)> {
        DEFINITION_INDEXES.of_path(path)
    }

    // #875: concurrent callers for one file wait for one build and share it; another file
    // builds alongside, and a build that panics lets the next caller build.
    #[test]
    fn file_cache_builds_each_file_once_for_concurrent_callers() {
        let cache: FileCache<u32> = FileCache::with_capacity(4);
        let id = |path: &str| DwarfFileId {
            path: path.to_string(),
            dev: 1,
            ino: 2,
            len: 3,
            mtime: (4, 0),
            ctime: (5, 0),
            build_id: None,
        };
        let (a, b) = (id("/a"), id("/b"));
        let builds = AtomicUsize::new(0);
        let build = || {
            builds.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(200));
            7
        };
        std::thread::scope(|s| {
            let calls: Vec<_> = (0..3)
                .map(|_| s.spawn(|| *cache.get_or_build(&a, build)))
                .chain([s.spawn(|| *cache.get_or_build(&b, build))])
                .collect();
            for c in calls {
                assert_eq!(c.join().unwrap(), 7);
            }
        });
        assert_eq!(builds.load(Ordering::SeqCst), 2, "one build per file");
        let c = id("/c");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cache.get_or_build(&c, || panic!("build failed"))
        }));
        assert!(panicked.is_err());
        assert_eq!(*cache.get_or_build(&c, || 9), 9);
    }

    /// What `step` returns, from a run during which no index left the cache to make room:
    /// tests running in parallel may fill its 4 files at any time (#629).
    fn without_evictions<T>(mut step: impl FnMut() -> T) -> T {
        let evictions = || {
            DEFINITION_INDEXES.evictions.load(Ordering::Relaxed)
                + TYPE_UNIT_INDEXES.evictions.load(Ordering::Relaxed)
        };
        for _ in 0..50 {
            let before = evictions();
            let out = step();
            if evictions() == before {
                return out;
            }
        }
        panic!("indexes kept being evicted");
    }

    /// A file changed less than a clock tick before it is read, or stamped in the future,
    /// is not cached: a write in the same tick would keep its mtime and ctime (#629).
    #[test]
    fn files_changed_just_before_a_read_are_not_settled() {
        let dir = crate::review::test_support::scratch("629-settled");
        let path = dir.join("f");
        fs::write(&path, b"x").unwrap();
        let meta = fs::metadata(&path).unwrap();
        let written = meta.modified().unwrap();
        let ms = std::time::Duration::from_millis;
        assert!(!settled(&meta, written));
        assert!(!settled(&meta, written + ms(10)));
        assert!(settled(&meta, written + ms(3000)));
        let now = SystemTime::now();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(now + std::time::Duration::from_secs(3600))
            .unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert!(!settled(&meta, now + std::time::Duration::from_secs(3)));
    }

    /// A DWARF 2 member location block is read only when it is a lone
    /// `DW_OP_plus_uconst` (#638).
    #[test]
    fn member_location_blocks_are_a_lone_plus_uconst() {
        let encoding = gimli::Encoding {
            address_size: 8,
            format: gimli::Format::Dwarf32,
            version: 2,
        };
        let read = |bytes: &[u8]| {
            lone_plus_uconst(
                gimli::EndianSlice::new(bytes, gimli::RunTimeEndian::Little),
                encoding,
            )
        };
        assert_eq!(read(&[0x23, 0x10]), Some(16));
        assert_eq!(read(&[0x23, 0x80, 0x01]), Some(128));
        assert_eq!(read(&[0x23, 0x10, 0x06]), None, "plus_uconst then deref");
        assert_eq!(read(&[0x10, 0x05]), None, "constu");
        assert_eq!(read(&[]), None);
    }

    /// Each timestamp gets its own margin: on vfat (2 s mtime, 10 ms ctime) the
    /// whole-second mtime keeps the file unsettled for 2 s even though the ctime has
    /// nanoseconds (#633).
    #[test]
    fn each_timestamp_gets_its_own_settle_margin() {
        let at = |secs: u64, ms: u64| {
            SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(secs)
                + std::time::Duration::from_millis(ms)
        };
        let both = |m: (i64, i64), c: (i64, i64), started| {
            [m, c]
                .into_iter()
                .all(|(secs, nsec)| stamp_settled(secs, nsec, started))
        };
        let (whole, fine) = ((1000, 0), (1000, 500_000_000));
        // A fine stamp: settled 30 ms after it.
        assert!(!stamp_settled(fine.0, fine.1, at(1000, 510)));
        assert!(stamp_settled(fine.0, fine.1, at(1000, 540)));
        // A whole-second stamp: settled 2 s after it.
        assert!(!stamp_settled(whole.0, whole.1, at(1000, 600)));
        assert!(!stamp_settled(whole.0, whole.1, at(1001, 990)));
        assert!(stamp_settled(whole.0, whole.1, at(1002, 0)));
        // Mixed precisions: the coarse mtime still needs its 2 s, either way round.
        assert!(!both(whole, fine, at(1000, 600)));
        assert!(!both(fine, whole, at(1000, 600)));
        assert!(!both(whole, fine, at(1001, 500)));
        assert!(both(whole, fine, at(1002, 0)));
        assert!(both(fine, fine, at(1000, 600)));
        // Stamps before the epoch or with nanoseconds out of range are never settled.
        assert!(!stamp_settled(-1, 0, at(5000, 0)));
        assert!(!stamp_settled(1000, -1, at(5000, 0)));
    }

    /// Needs g++ (clang++ too when installed). `Big` is only declared in main.cpp's unit
    /// (clang's limited debug info; gcc with -femit-struct-debug-baseonly) and defined in
    /// big.cpp's. Its definitions are found through an index built once per file and
    /// rebuilt when the binary is rebuilt in place (#620).
    #[test]
    fn declared_return_types_use_an_index_rebuilt_with_the_binary() {
        let mut runs = vec![("g++", vec!["-femit-struct-debug-baseonly"])];
        if std::process::Command::new("clang++")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            runs.push(("clang++", vec![]));
        }
        let main = "#include \"big.h\"\n\
                    extern \"C\" __attribute__((noinline)) Big mk(long x) { return Big(x); }\n\
                    int main(int c, char **) { return (int)mk(c).a; }\n";
        let trivial = "struct Big { long a; Big(long x); };\n";
        let with_dtor = "struct Big { long a; Big(long x); ~Big(); };\n";
        for (cc, flags) in runs {
            let dir = crate::review::test_support::scratch(&format!("620-index-{cc}"));
            let prog = dir.join("prog");
            let path = prog.to_str().unwrap().to_string();
            let build = |header: &str, dtor: &str| {
                fs::write(dir.join("big.h"), header).unwrap();
                fs::write(
                    dir.join("big.cpp"),
                    format!("#include \"big.h\"\nBig::Big(long x) : a(x) {{}}\n{dtor}"),
                )
                .unwrap();
                fs::write(dir.join("main.cpp"), main).unwrap();
                let mut args = vec!["-O0", "-g", "big.cpp", "main.cpp", "-o", "prog"];
                args.extend(flags.iter().copied());
                compile(&dir, cc, &args);
                let data = fs::read(&prog).unwrap();
                let file = object::File::parse(&*data).unwrap();
                file.symbols()
                    .find(|s| s.name() == Ok("mk"))
                    .map(|s| s.address())
                    .expect("mk")
            };
            let pc = build(trivial, "");
            wait_settled(&prog);
            let (ty, passing, built) = without_evictions(|| {
                let (ty, passing) = return_passing(&path, pc).unwrap();
                (ty, passing, indexes_of(&path))
            });
            assert!(ty.is_some_and(|t| t.0 == "struct Big"), "{cc}");
            assert_eq!(passing, CallPassing::Value, "{cc}");
            assert_eq!(built.len(), 1, "{cc}: no index was built");
            assert!(built[0]
                .1
                .definitions
                .as_ref()
                .is_some_and(|d| !d.is_empty()));
            let (built, again, reused) = without_evictions(|| {
                let built = indexes_of(&path);
                let (_, again) = return_passing(&path, pc).unwrap();
                (built, again, indexes_of(&path))
            });
            assert_eq!(again, CallPassing::Value, "{cc}");
            assert!(
                built.len() == 1 && reused.len() == 1 && Arc::ptr_eq(&built[0].1, &reused[0].1),
                "{cc}: the index was built again"
            );
            let pc = build(with_dtor, "Big::~Big() {}\n");
            wait_settled(&prog);
            let (passing, rebuilt) = without_evictions(|| {
                let (_, passing) = return_passing(&path, pc).unwrap();
                (passing, indexes_of(&path))
            });
            assert!(
                matches!(passing, CallPassing::Reference(_)),
                "{cc}: the rebuilt binary was read with the old index: {passing:?}"
            );
            assert!(
                rebuilt.len() == 1
                    && rebuilt[0].0 != built[0].0
                    && !Arc::ptr_eq(&built[0].1, &rebuilt[0].1),
                "{cc}: the old index was kept"
            );
        }
    }

    /// Needs g++ (clang++ too when installed). With -fdebug-types-section `type_layout`
    /// finds a struct defined only in a type unit and names its members from theirs, also
    /// through a typedef, an anonymous struct and gcc's DWARF 4 `DW_FORM_ref_sig8`; each
    /// type unit is found by signature through an index kept with the file (#629).
    #[test]
    fn type_layout_follows_type_units() {
        let src = "namespace tu { struct Pt { long x; long y; }; }\n\
                   typedef tu::Pt PtAlias;\n\
                   struct Outer { tu::Pt p; PtAlias pa; int k; struct { tu::Pt in; }; };\n\
                   typedef struct { tu::Pt q; } Anon;\n\
                   Outer g_outer; Anon g_anon;\n\
                   int main() { return (int)(g_outer.p.x + g_outer.pa.y + g_anon.q.y); }\n";
        let mut runs = vec![("g++", "-gdwarf-4"), ("g++", "-gdwarf-5")];
        if std::process::Command::new("clang++")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            runs.push(("clang++", "-gdwarf-4"));
            runs.push(("clang++", "-gdwarf-5"));
        }
        for (cc, version) in runs {
            let run = format!("{cc} {version}");
            let dir = crate::review::test_support::scratch(&format!("629-tu-{cc}{version}"));
            fs::write(dir.join("t.cpp"), src).unwrap();
            let args = [
                "-O0",
                "-g",
                version,
                "-fdebug-types-section",
                "t.cpp",
                "-o",
                "t",
            ];
            compile(&dir, cc, &args);
            let prog = dir.join("t");
            let path = prog.to_str().unwrap().to_string();
            wait_settled(&prog);
            let (name, size, members) = type_layout(&path, "Outer", 1).unwrap();
            assert_eq!((name.as_str(), size), ("Outer", Some(56)), "{run}");
            let got: Vec<(&str, u64)> = members
                .iter()
                .map(|m| (m.name.as_str(), m.offset.unwrap()))
                .collect();
            assert_eq!(
                got,
                [
                    ("p", 0),
                    ("p.x", 0),
                    ("p.y", 8),
                    ("pa", 16),
                    ("pa.x", 16),
                    ("pa.y", 24),
                    ("k", 32),
                    ("in", 40),
                    ("in.x", 40),
                    ("in.y", 48),
                ],
                "{run}: {members:?}"
            );
            let p = &members[0];
            assert_eq!(
                (p.type_name.as_str(), p.size),
                ("struct Pt", Some(16)),
                "{run}"
            );
            assert!(
                members
                    .iter()
                    .all(|m| m.type_name != "?" && m.size.is_some()),
                "{run}: {members:?}"
            );
            assert_eq!(members[1].kind, Some(ScalarKind::Signed), "{run}");
            let (_, _, anon) = type_layout(&path, "Anon", 1).unwrap();
            let got: Vec<&str> = anon.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(got, ["q", "q.x", "q.y"], "{run}: {anon:?}");
            assert_eq!(anon[0].type_name, "struct Pt", "{run}");
            // The index has every type unit, each found again at its offset.
            let checked = with_dwarf(&path, |dwarf| {
                let index = TypeUnitIndex::build(dwarf);
                let units = index.units.as_ref().unwrap();
                for (sig, at) in units {
                    let h = unit_header_at(dwarf, at.in_types, at.unit).unwrap();
                    assert_eq!(h.offset().0, at.unit, "{run}");
                    assert_eq!(type_signature(&h).map(|(s, _)| s.0), Some(*sig), "{run}");
                    let (unit, to) = type_unit(dwarf, gimli::DebugTypeSignature(*sig)).unwrap();
                    assert_eq!((unit.header.offset().0, to), (at.unit, at.type_offset));
                }
                Ok(Some(units.keys().copied().collect::<Vec<_>>()))
            })
            .unwrap()
            .unwrap_or_default();
            assert!(checked.len() >= 3, "{run}: {checked:?}");
            // Looking a signature up through the settled file keeps its index, which the
            // next lookup reuses...
            let found = |sig: u64| {
                with_dwarf(&path, |d| {
                    Ok(type_unit(d, gimli::DebugTypeSignature(sig)).map(|_| ()))
                })
                .unwrap()
                .is_some()
            };
            let (kept, reused) = without_evictions(|| {
                assert!(found(checked[0]), "{run}");
                let kept = TYPE_UNIT_INDEXES.of_path(&path);
                assert!(found(checked[0]), "{run}");
                (kept, TYPE_UNIT_INDEXES.of_path(&path))
            });
            assert!(
                kept.len() == 1
                    && reused.len() == 1
                    && Arc::ptr_eq(&kept[0].1, &reused[0].1)
                    && kept[0]
                        .1
                        .units
                        .as_ref()
                        .is_some_and(|u| u.len() == checked.len()),
                "{run}: the type unit index was not kept"
            );
            // ...and is replaced when the binary is rebuilt at the same path.
            fs::write(
                dir.join("t.cpp"),
                src.replace("long x; long y;", "long x; long y; long z;"),
            )
            .unwrap();
            compile(&dir, cc, &args);
            wait_settled(&prog);
            let (_, size, _) = type_layout(&path, "Pt", 0).unwrap();
            assert_eq!(size, Some(24), "{run}: the rebuilt binary was not read");
            let sig = with_dwarf(&path, |d| {
                Ok(TypeUnitIndex::build(d)
                    .units
                    .and_then(|u| u.keys().next().copied()))
            })
            .unwrap()
            .unwrap();
            let rebuilt = without_evictions(|| {
                assert!(found(sig), "{run}");
                TYPE_UNIT_INDEXES.of_path(&path)
            });
            assert!(
                rebuilt.len() == 1
                    && rebuilt[0].0 != kept[0].0
                    && !Arc::ptr_eq(&rebuilt[0].1, &kept[0].1)
                    && rebuilt[0]
                        .1
                        .units
                        .as_ref()
                        .is_some_and(|u| u.contains_key(&sig)),
                "{run}: the old type unit index was kept"
            );
        }
    }

    /// #442: member, pointee and typedef types given as `DW_FORM_ref_addr` references into
    /// another unit (Go writes every member type so; gcc LTO and dwz-style output too) are
    /// named, sized and classified there, nested structs expand from there, and a
    /// `DW_FORM_ref_addr` back into the unit it is read in resolves locally.
    #[test]
    fn type_layout_follows_ref_addr_types_across_units() {
        use gimli::write::{self, AttributeValue as V, DebugInfoRef, LineProgram, UnitEntryId};
        let encoding = gimli::Encoding {
            format: gimli::Format::Dwarf32,
            version: 4,
            address_size: 8,
        };
        let mut out = write::Dwarf::new();
        let name = |s: &str| V::String(s.as_bytes().to_vec());
        let add = |unit: &mut write::Unit, tag, attrs: Vec<(gimli::DwAt, V)>| {
            let root = unit.root();
            let id = unit.add(root, tag);
            for (at, v) in attrs {
                unit.get_mut(id).set(at, v);
            }
            id
        };
        let member = |unit: &mut write::Unit, parent: UnitEntryId, n: &str, ty: V, at: u64| {
            let id = unit.add(parent, gimli::DW_TAG_member);
            let die = unit.get_mut(id);
            die.set(gimli::DW_AT_name, name(n));
            die.set(gimli::DW_AT_type, ty);
            die.set(gimli::DW_AT_data_member_location, V::Udata(at));
        };

        // Unit 1 holds the types: `int`, `unsigned char`, `typedef int tint` and
        // `struct T { tint x; unsigned char c; }`, whose references are all
        // `DW_FORM_ref_addr`, into unit 1 itself.
        let u1 = out
            .units
            .add(write::Unit::new(encoding, LineProgram::none()));
        let unit = out.units.get_mut(u1);
        let base = |n: &str, size: u64, ate| {
            vec![
                (gimli::DW_AT_name, name(n)),
                (gimli::DW_AT_byte_size, V::Udata(size)),
                (gimli::DW_AT_encoding, V::Encoding(ate)),
            ]
        };
        let int = add(
            unit,
            gimli::DW_TAG_base_type,
            base("int", 4, gimli::DW_ATE_signed),
        );
        let uchar = add(
            unit,
            gimli::DW_TAG_base_type,
            base("unsigned char", 1, gimli::DW_ATE_unsigned_char),
        );
        let in_u1 = |id| V::DebugInfoRef(DebugInfoRef::Entry(u1, id));
        let tint = add(
            unit,
            gimli::DW_TAG_typedef,
            vec![
                (gimli::DW_AT_name, name("tint")),
                (gimli::DW_AT_type, in_u1(int)),
            ],
        );
        let t = add(
            unit,
            gimli::DW_TAG_structure_type,
            vec![
                (gimli::DW_AT_name, name("T")),
                (gimli::DW_AT_byte_size, V::Udata(8)),
            ],
        );
        member(unit, t, "x", in_u1(tint), 0);
        member(unit, t, "c", in_u1(uchar), 4);

        // Unit 2: `struct S { int a; T *p; T t; }`, `typedef tint myint` and
        // `typedef T TAlias`, every type but `T *` in unit 1.
        let u2 = out
            .units
            .add(write::Unit::new(encoding, LineProgram::none()));
        let unit = out.units.get_mut(u2);
        let ptr = add(
            unit,
            gimli::DW_TAG_pointer_type,
            vec![
                (gimli::DW_AT_byte_size, V::Udata(8)),
                (gimli::DW_AT_type, in_u1(t)),
            ],
        );
        add(
            unit,
            gimli::DW_TAG_typedef,
            vec![
                (gimli::DW_AT_name, name("myint")),
                (gimli::DW_AT_type, in_u1(tint)),
            ],
        );
        add(
            unit,
            gimli::DW_TAG_typedef,
            vec![
                (gimli::DW_AT_name, name("TAlias")),
                (gimli::DW_AT_type, in_u1(t)),
            ],
        );
        let s = add(
            unit,
            gimli::DW_TAG_structure_type,
            vec![
                (gimli::DW_AT_name, name("S")),
                (gimli::DW_AT_byte_size, V::Udata(24)),
            ],
        );
        member(unit, s, "a", in_u1(int), 0);
        member(unit, s, "p", V::UnitRef(ptr), 8);
        member(unit, s, "t", in_u1(t), 16);

        let mut sections =
            write::Sections::new(write::EndianVec::new(gimli::RunTimeEndian::Little));
        out.write(&mut sections).unwrap();
        let dwarf = gimli::Dwarf::load(|id| -> gimli::Result<Reader<'_>> {
            let bytes = sections.get(id).map_or(&[][..], |w| w.slice());
            Ok(gimli::EndianSlice::new(bytes, gimli::RunTimeEndian::Little))
        })
        .unwrap();

        let (resolved, size, members) = find_type_layout(&dwarf, "S", 1, None)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!((resolved.as_str(), size), ("S", Some(24)));
        let got: Vec<_> = members
            .iter()
            .map(|m| {
                (
                    m.name.as_str(),
                    m.type_name.as_str(),
                    m.offset,
                    m.size,
                    m.kind,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("a", "int", Some(0), Some(4), Some(ScalarKind::Signed)),
                (
                    "p",
                    "struct T *",
                    Some(8),
                    Some(8),
                    Some(ScalarKind::Pointer)
                ),
                ("t", "struct T", Some(16), Some(8), None),
                ("t.x", "tint", Some(16), Some(4), Some(ScalarKind::Signed)),
                (
                    "t.c",
                    "unsigned char",
                    Some(20),
                    Some(1),
                    Some(ScalarKind::Unsigned)
                ),
            ]
        );
        // A typedef in unit 2 leads to the struct in unit 1.
        let (resolved, size, members) = find_type_layout(&dwarf, "TAlias", 0, None)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!((resolved.as_str(), size, members.len()), ("T", Some(8), 2));

        // Unit 2's pointer type and `myint`, read directly.
        let mut headers = dwarf.units();
        headers.next().unwrap().unwrap();
        let second = dwarf.unit(headers.next().unwrap().unwrap()).unwrap();
        let find = |tag| {
            let mut entries = second.entries();
            while let Some(die) = entries.next_dfs().unwrap() {
                if die.tag() == tag {
                    return die.offset();
                }
            }
            panic!("no {tag} in unit 2");
        };
        let (ptr, myint) = (
            find(gimli::DW_TAG_pointer_type),
            find(gimli::DW_TAG_typedef),
        );
        assert_eq!(
            describe_type(&dwarf, &second, ptr, 0),
            ("struct T *".to_string(), Some(8))
        );
        assert_eq!(
            describe_type(&dwarf, &second, myint, 0),
            ("myint".to_string(), Some(4))
        );
        assert_eq!(
            scalar_kind(&dwarf, &second, myint, 0),
            Some(ScalarKind::Signed)
        );
        assert_eq!(
            scalar_kind(&dwarf, &second, ptr, 0),
            Some(ScalarKind::Pointer)
        );
    }

    /// Needs g++ (clang++ too when installed). Bitfield positions come out the same from
    /// DWARF 5's `DW_AT_data_bit_offset` (gcc) and from the older MSB-relative
    /// `DW_AT_bit_offset` (gcc's DWARF 4, clang at 4 and 5), and match where the program
    /// itself finds each field's bits by setting it and dumping the struct (#633).
    #[test]
    fn bitfield_offsets_match_the_program() {
        let src = r#"#include <cstddef>
#include <cstdio>
#include <cstring>
struct BF {
  unsigned a : 3; unsigned b : 5; unsigned c : 7;   // one storage unit
  int s : 4;                                        // signed
  char ch;
  unsigned short after : 3; signed char sc : 2;     // after a char
  long long wide : 40; long long rest : 24;
};
struct __attribute__((packed)) Straddle {
  char ch;
  unsigned x : 20; unsigned y : 20;                 // y straddles x's int
  int z : 7; long long q : 33;
};
enum E { E0, E15 = 15 }; enum E8 : unsigned char { G0 };
struct T2 { char pad; E e : 3; E f : 4; E8 g : 3; };    // enums past a char
BF g_bf; Straddle g_st; T2 g_t2;
template <class T, class F> void pos(const char *ty, const char *name, F set) {
  T t; memset(&t, 0, sizeof t); set(t);
  unsigned char *p = (unsigned char *)&t; int lo = -1, hi = -1;
  for (int i = 0; i < (int)sizeof t * 8; i++)
    if (p[i / 8] >> (i % 8) & 1) { if (lo < 0) lo = i; hi = i; }
  printf("%s %s %d %d\n", ty, name, lo, hi - lo + 1);
}
#define P(T, f) pos<T>(#T, #f, [](T &t) { t.f = -1; })
int main() {
  P(BF, a); P(BF, b); P(BF, c); P(BF, s); P(BF, after); P(BF, sc); P(BF, wide); P(BF, rest);
  P(Straddle, x); P(Straddle, y); P(Straddle, z); P(Straddle, q);
  pos<T2>("T2", "e", [](T2 &t) { t.e = (E)7; });
  pos<T2>("T2", "f", [](T2 &t) { t.f = (E)15; });
  pos<T2>("T2", "g", [](T2 &t) { t.g = (E8)7; });
  printf("T2 pad 0 8\nT2 size %d 0\n", (int)sizeof(T2));
  printf("BF ch %d 8\nStraddle ch %d 8\n", (int)offsetof(BF, ch) * 8, (int)offsetof(Straddle, ch) * 8);
  printf("BF size %d 0\nStraddle size %d 0\n", (int)sizeof(BF), (int)sizeof(Straddle));
  return 0;
}
"#;
        let mut runs = vec![
            ("g++", "-gdwarf-2"),
            ("g++", "-gdwarf-4"),
            ("g++", "-gdwarf-5"),
        ];
        if std::process::Command::new("clang++")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            runs.push(("clang++", "-gdwarf-2"));
            runs.push(("clang++", "-gdwarf-4"));
            runs.push(("clang++", "-gdwarf-5"));
        }
        for (cc, version) in runs {
            let run = format!("{cc} {version}");
            let dir = crate::review::test_support::scratch(&format!("633-bf-{cc}{version}"));
            fs::write(dir.join("bf.cpp"), src).unwrap();
            compile(
                &dir,
                cc,
                &["-O0", "-g", version, "-w", "bf.cpp", "-o", "bf"],
            );
            let prog = dir.join("bf");
            let out = std::process::Command::new(&prog).output().unwrap();
            assert!(out.status.success(), "{run}");
            // (type, field) -> (first bit, bits) as the program laid them out.
            let truth: HashMap<(String, String), (u64, u64)> = String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .map(|l| {
                    let f: Vec<&str> = l.split(' ').collect();
                    (
                        (f[0].to_string(), f[1].to_string()),
                        (f[2].parse().unwrap(), f[3].parse().unwrap()),
                    )
                })
                .collect();
            eprintln!("{run}: {truth:?}");
            let path = prog.to_str().unwrap();
            for (ty, fields) in [
                (
                    "BF",
                    &["a", "b", "c", "s", "ch", "after", "sc", "wide", "rest"][..],
                ),
                ("Straddle", &["ch", "x", "y", "z", "q"][..]),
                ("T2", &["pad", "e", "f", "g"][..]),
            ] {
                let (_, size, members) = type_layout(path, ty, 0).unwrap();
                let key = |f: &str| (ty.to_string(), f.to_string());
                assert_eq!(size, Some(truth[&key("size")].0), "{run} {ty}");
                let got: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
                assert_eq!(got, fields, "{run} {ty}");
                for m in &members {
                    let (lo, bits) = truth[&key(&m.name)];
                    let at = format!("{run} {ty}.{}: {m:?}", m.name);
                    assert_eq!(m.offset, Some(lo / 8), "{at}");
                    if ["ch", "pad"].contains(&m.name.as_str()) {
                        assert_eq!((m.bit_size, m.bit_offset), (None, None), "{at}");
                        continue;
                    }
                    assert_eq!((m.bit_size, m.bit_offset), (Some(bits), Some(lo)), "{at}");
                    if ty == "T2" {
                        continue; // enums: their encoding is not under test
                    }
                    let signed = ["s", "sc", "wide", "rest", "z", "q"].contains(&m.name.as_str());
                    let kind = if signed {
                        ScalarKind::Signed
                    } else {
                        ScalarKind::Unsigned
                    };
                    assert_eq!(m.kind, Some(kind), "{at}");
                }
            }
            // Nested: a bitfield struct inside another is placed from the outer start.
            let wrapped = wrapped_straddle(&dir, cc, version);
            let y = wrapped.iter().find(|m| m.name == "st.y").expect("st.y");
            let (lo, bits) = truth[&("Straddle".to_string(), "y".to_string())];
            assert_eq!(
                (y.offset, y.bit_offset, y.bit_size),
                (Some(8 + lo / 8), Some(64 + lo), Some(bits)),
                "{run}: {wrapped:?}"
            );
        }
    }

    /// The members of `Wrap` (a long, then the bitfield test's `Straddle` at byte 8),
    /// expanded one level.
    fn wrapped_straddle(dir: &Path, cc: &str, version: &str) -> Vec<Member> {
        fs::write(
            dir.join("w.cpp"),
            "struct __attribute__((packed)) Straddle { char ch; unsigned x : 20; \
             unsigned y : 20; int z : 7; long long q : 33; };\n\
             struct Wrap { long l; Straddle st; } g_w;\nint main() { return 0; }\n",
        )
        .unwrap();
        compile(dir, cc, &["-O0", "-g", version, "w.cpp", "-o", "w"]);
        type_layout(dir.join("w").to_str().unwrap(), "Wrap", 1)
            .unwrap()
            .2
    }

    /// Needs g++. A virtual base stays off the non-virtual layout however deep the
    /// non-virtual base chain holding it runs (#718): under 21 levels (`DD : L20`, `L0`'s
    /// vptr at 0 and `a` at 8), a vbase offset landing on `L0::a` or the vptr is refused
    /// and the genuine one placed; under 70 levels (`DK : K70`, past the old limit of 64,
    /// #741) it is placed too; past the nesting limit of 256 (`DJ : J260`) the layout
    /// cannot be measured whole and the virtual base is refused.
    #[test]
    fn cpp_virtual_bases_stay_off_deep_base_chains() {
        let mut src = String::from("struct L0 { virtual void f() {} int a; };\n");
        for i in 1..=20 {
            src += &format!("struct L{i} : L{} {{}};\n", i - 1);
        }
        src += "struct K0 { virtual void f() {} int a; };\n";
        for i in 1..=70 {
            src += &format!("struct K{i} : K{} {{}};\n", i - 1);
        }
        src += "struct J0 { virtual void f() {} int a; };\n";
        for i in 1..=260 {
            src += &format!("struct J{i} : J{} {{}};\n", i - 1);
        }
        src += "struct W2 { int v; };\n\
                struct DD : L20, virtual W2 { int z; } g_dd;\n\
                struct DK : K70, virtual W2 { int z; } g_dk;\n\
                struct DJ : J260, virtual W2 { int z; } g_dj;\n\
                int main() { return g_dd.z + g_dk.z + g_dj.z; }\n";
        for (cc, flags) in cxx_runs(&[&["-gdwarf-5"], &["-gdwarf-4", "-fdebug-types-section"]]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("718-deep-{tag}"));
            fs::write(dir.join("d.cpp"), &src).unwrap();
            let mut args = vec!["-O0", "-g"];
            args.extend(flags);
            if cc.contains("clang") {
                args.push("-fstandalone-debug");
            }
            args.extend(["d.cpp", "-o", "d"]);
            compile(&dir, cc, &args);
            let path = dir.join("d");
            let path = path.to_str().unwrap();
            let facts = |class: &'static str, vbase: i64| {
                move |obj: u64, _: u64, _: u8| {
                    Some(VtableFacts {
                        vbase_offset: vbase - obj as i64,
                        offset_to_top: -(obj as i64),
                        subobjects: [(class, 0, false), ("W2", vbase as u64, true)]
                            .iter()
                            .map(|(c, at, v)| Subobject {
                                class: c.to_string(),
                                at: *at,
                                virtual_base: *v,
                                address_point: false,
                            })
                            .collect::<Vec<_>>()
                            .into(),
                        construction: None,
                    })
                }
            };
            let placed = |ty: &str, read: &VbaseReader<'_>| {
                let (_, _, members) = type_layout_live(path, ty, 1, Some(read)).unwrap();
                members.iter().find(|m| m.name == "W2").unwrap().offset
            };
            assert_eq!(placed("DD", &facts("DD", 16)), Some(16), "{tag}");
            assert_eq!(placed("DD", &facts("DD", 8)), None, "{tag}: onto L0::a");
            assert_eq!(placed("DD", &facts("DD", 0)), None, "{tag}: onto the vptr");
            assert_eq!(placed("DK", &facts("DK", 16)), Some(16), "{tag}: 70 levels");
            assert_eq!(placed("DK", &facts("DK", 8)), None, "{tag}: onto K0::a");
            assert_eq!(
                placed("DJ", &facts("DJ", 16)),
                None,
                "{tag}: past the limit"
            );
        }
    }

    /// gcc's DWARF, clang's DWARF and a demangled RTTI name spell one template class
    /// alike once canonical (#718), and different classes stay apart.
    #[test]
    fn template_spellings_are_canonical() {
        for (a, b) in [
            // gcc DWARF, demangler / clang.
            ("Box<long int, 3>", "Box<long, 3>"),
            ("Box<long unsigned int, 1>", "Box<unsigned long, 1>"),
            ("Box<long long int, 1>", "Box<long long, 1>"),
            ("Box<short int, 1>", "Box<short, 1>"),
            ("Box<short unsigned int, 1>", "Box<unsigned short, 1>"),
            ("Box<unsigned int, 3>", "Box<unsigned, 3>"),
            ("Box<signed char, 1>", "Box<signed char,1>"),
            ("Box<Box<char, 1>, 2>", "Box<Box<char,1> ,2>"),
            ("Box<Box<char, 1> >", "Box<Box<char, 1>>"),
            ("P1<char const*>", "P1<const char *>"),
            ("P1<const ns::In>", "P1<ns::In const>"),
            ("P1<const volatile int>", "P1<int volatile const>"),
            (
                "P1<const n1::Box<long int, 1>*>",
                "P1<n1::Box<long, 1> const*>",
            ),
            ("P1<int [3]>", "P1<int[3]>"),
            ("P1<int (*)(int)>", "P1<int(*)(int)>"),
            ("P1<long double>", "P1<double long>"),
            (
                "NT<'a', true, 7, -3, 9>",
                "NT<(char)97, true, (unsigned int)7, (long)-3, (unsigned long)9>",
            ),
            (
                "NT<'a', true, 7U, -3L, 9UL>",
                "NT<'\x61', true, 0x7, -3, 011>",
            ),
            ("NT<'\n'>", "NT<(char)10>"),
            (
                "(anonymous namespace)::Box<int, 1>",
                "(anonymous namespace)::Box<int,1>",
            ),
            ("n1::Box<int, 1>::In", "n1::Box<int,1>::In"),
            ("Box<long int, 3>.x", "Box<long, 3>.x"),
        ] {
            assert_eq!(canonical_type_name(a), canonical_type_name(b), "{a} / {b}");
            assert!(same_type_spelling(a, b), "{a} / {b}");
            for x in [a, b] {
                let once = canonical_type_name(x);
                assert_eq!(canonical_type_name(&once), once, "{x}");
            }
        }
        for (a, b) in [
            ("Box<char, 1>", "Box<signed char, 1>"),
            ("Box<char, 1>", "Box<unsigned char, 1>"),
            ("Box<long, 1>", "Box<long long, 1>"),
            ("Box<long, 1>", "Box<unsigned long, 1>"),
            ("Box<int, 1>", "Box<int, 2>"),
            ("Box<int*, 1>", "Box<int, 1>"),
            ("Box<const int*, 1>", "Box<int* const, 1>"),
            ("Box<int, 1>", "Bax<int, 1>"),
            ("n1::Box<int, 1>", "n2::Box<int, 1>"),
            ("Box<double, 1>", "Box<long double, 1>"),
        ] {
            assert_ne!(canonical_type_name(a), canonical_type_name(b), "{a} / {b}");
            assert!(!same_type_spelling(a, b), "{a} / {b}");
            for x in [a, b] {
                let once = canonical_type_name(x);
                assert_eq!(canonical_type_name(&once), once, "{x}");
            }
        }
        // A character template argument is not the integer of its code (#718).
        for (a, b) in [
            ("A<'a'>", "A<97>"),
            ("A<(char)97>", "A<97>"),
            ("D<'\\000'>", "D<0>"),
            ("D<(char)0>", "D<0>"),
            ("A<(signed char)97>", "A<(char)97>"),
            ("A<int& &>", "A<int&&>"),
            // A literal of several characters is no character's form.
            ("A<'97'>", "A<'a'>"),
            ("A<'12'>", "A<'\\f'>"),
            ("A<'97'>", "A<(char)97>"),
            ("A<'9'>", "A<(char)9>"),
            // An octal escape has at most 3 digits: these are ints of several characters.
            ("A<'\\0101'>", "A<'A'>"),
            ("A<'\\1011'>", "A<'\\t'>"),
            ("A<'\\0000'>", "A<'\\0'>"),
            ("A<'\\7777'>", "A<(char)-1>"),
            ("A<'\\37777777577'>", "A<(char)127>"),
            ("A<'\\47777777777'>", "A<(char)-1>"),
            // A code a `char` does not hold is not its low byte (#761).
            ("A<'\\x161'>", "A<'a'>"),
            ("A<'\\x+61'>", "A<'a'>"),
            ("A<'\\x-9f'>", "A<'a'>"),
            ("A<'\u{663}'>", "A<'c'>"),
            ("A<'\u{e9}'>", "A<(char)233>"),
            // A universal character name a `char` does not hold as one byte, or of the
            // wrong length, is no character's form (#773); nor is a code past `char16_t`.
            ("A<'\\u0663'>", "A<'c'>"),
            ("A<'\\u0663'>", "A<(char)99>"),
            ("A<'\\u00e9'>", "A<(char)233>"),
            ("A<u8'\\u00e9'>", "A<u8'\\xe9'>"),
            ("A<'\\u61'>", "A<'a'>"),
            ("A<'\\U0061'>", "A<'a'>"),
            ("A<'\\u+061'>", "A<'a'>"),
            ("A<u'\\u06633'>", "A<u'\\x663'>"),
            ("A<u'\\U00010663'>", "A<u'\\x663'>"),
            ("A<'\\777'>", "A<(char)-1>"),
            ("A<u8'\\777'>", "A<u8'\\xff'>"),
            ("A<u'\\ud800'>", "A<u'\\ud801'>"),
            // A cast reads its value in the type's width (#773): never another class's.
            ("A<(unsigned)-1>", "A<-1>"),
            ("A<(short)65535>", "A<65535>"),
            ("Box<Ya<(char16_t)-1>>", "Box<Ya<-1> >"),
            ("Box<Yc<(char8_t)-1>>", "Box<Yc<-1> >"),
            ("Box<Yd<(char32_t)-1>>", "Box<Yd<-1> >"),
            ("A<(double)1>", "A<1>"),
        ] {
            assert_ne!(canonical_type_name(a), canonical_type_name(b), "{a} / {b}");
            assert!(!same_type_spelling(a, b), "{a} / {b}");
        }
        for (a, b) in [
            ("D<'\\000'>", "D<(char)0>"),
            ("A<'\\377'>", "A<(char)-1>"),
            // gcc's negative `char`: its sign-extended value in octal.
            ("A<'\\37777777777'>", "A<(char)-1>"),
            ("A<'\\xff'>", "A<(char)-1>"),
            ("A<'\\37777777637'>", "A<(char)-97>"),
            ("A<'\\x61'>", "A<'a'>"),
            ("A<'\\x061'>", "A<'a'>"),
            ("A<'a'>", "A<(char)97>"),
            ("A<'\\141'>", "A<'a'>"),
            ("A<'\\0'>", "A<'\\x0'>"),
            ("A<int &&>", "A<int&&>"),
            // Universal character names, as clang writes a wide code (#773), and wide
            // octal escapes past `\377`; a wide character is its integer, as gcc names it.
            ("A<u'\\u0663'>", "A<u'\\x663'>"),
            ("A<u'\u{663}'>", "A<u'\\x663'>"),
            ("A<u'\\U00000663'>", "A<u'\\x663'>"),
            ("A<L'\\777'>", "A<(wchar_t)511>"),
            ("A<L'\\777'>", "A<L'\\u01ff'>"),
            ("A<u'\\777'>", "A<(char16_t)511>"),
            ("A<U'\\U0010ffff'>", "A<U'\\x10ffff'>"),
            ("A<U'\\U00110000'>", "A<(char32_t)1114112>"),
            ("A<u'\\ud800'>", "A<u'\\xd800'>"),
            ("A<L'\\Uffffffff'>", "A<(wchar_t)-1>"),
            ("A<L'\\U80000000'>", "A<-2147483648>"),
            ("A<U'\\Uffffffff'>", "A<4294967295>"),
            ("Box<A<L'\\u0663'> >", "Box<A<1635> >"),
            ("Box<A<L'\\x663'>>", "Box<A<1635> >"),
            ("Box<A<L'\\Uffffffff'> >", "Box<A<-1> >"),
            // A plain `'\u0061'` is `'a'`: an ASCII code is one byte, as C++ reads it.
            ("A<'\\u0061'>", "A<'a'>"),
            ("A<'\\U00000061'>", "A<(char)97>"),
            ("A<u8'\\u0061'>", "A<u8'a'>"),
            // A cast reads its value in the type's width and signedness (#773).
            ("A<(unsigned)-1>", "A<4294967295>"),
            ("A<(unsigned int)4294967295>", "A<4294967295U>"),
            ("A<(short)65535>", "A<-1>"),
            ("A<(unsigned short)-1>", "A<65535>"),
            ("A<(int)4294967295>", "A<-1>"),
            ("A<(char16_t)-1>", "A<65535>"),
            ("A<(char8_t)-1>", "A<255>"),
            ("A<(char32_t)-1>", "A<4294967295>"),
            ("A<(wchar_t)4294967295>", "A<-1>"),
            (
                "A<(unsigned __int128)-1>",
                "A<340282366920938463463374607431768211455>",
            ),
            (
                "A<(__int128)340282366920938463463374607431768211455>",
                "A<-1>",
            ),
            (
                "A<(__int128)170141183460469231731687303715884105728>",
                "A<-170141183460469231731687303715884105728>",
            ),
            (
                "A<(unsigned __int128)0xffffffffffffffffffffffffffffffff>",
                "A<340282366920938463463374607431768211455>",
            ),
            ("Box<Ya<(char16_t)-1>>", "Box<Ya<65535> >"),
            ("Box<Ya<u'\\uffff'> >", "Box<Ya<65535> >"),
        ] {
            assert_eq!(canonical_type_name(a), canonical_type_name(b), "{a} / {b}");
        }
        // Typed, each constant keeps its type, as clang names it (#773); `int` is the
        // untyped integer's.
        for (a, typed) in [
            ("Box<X<L'a'> >", "Box<X<(wchar_t)97>>"),
            ("Box<X<(wchar_t)97>>", "Box<X<(wchar_t)97>>"),
            ("Box<X<97> >", "Box<X<97>>"),
            ("Box<X<(int)97>>", "Box<X<97>>"),
            ("Box<X<0x61>>", "Box<X<97>>"),
            ("Box<X<97U> >", "Box<X<(unsigned int)97>>"),
            ("Box<X<97ul>>", "Box<X<(unsigned long)97>>"),
            ("Box<Y<(unsigned)-1>>", "Box<Y<(unsigned int)4294967295>>"),
            ("Box<Y<4294967295U> >", "Box<Y<(unsigned int)4294967295>>"),
            ("Box<Y<(short)65535>>", "Box<Y<(short)-1>>"),
            ("Box<Y<L'\\Uffffffff'> >", "Box<Y<(wchar_t)-1>>"),
            ("Box<Y<u'\\uffff'> >", "Box<Y<(char16_t)65535>>"),
            ("Box<Y<(char16_t)-1>>", "Box<Y<(char16_t)65535>>"),
            ("Box<Y<u8'\\xff'> >", "Box<Y<(char8_t)255>>"),
            ("Box<X<'a'> >", "Box<X<(char)97>>"),
            ("Box<Q<-1L> >", "Box<Q<(long)-1>>"),
            ("Box<Q<(long)-1>>", "Box<Q<(long)-1>>"),
            (
                "Box<Q<(unsigned __int128)-1>>",
                "Box<Q<(unsigned __int128)340282366920938463463374607431768211455>>",
            ),
        ] {
            assert_eq!(typed_type_name(a), typed, "{a}");
            assert_eq!(typed_type_name(typed), typed, "{a}");
        }
        assert_ne!(
            typed_type_name("Box<X<L'a'>>"),
            typed_type_name("Box<X<97>>")
        );
        assert_ne!(typed_type_name("Ye<0x61>"), typed_type_name("Ye<L'a'>"));
        assert_eq!(typed_type_name("Ye<0x61>"), typed_type_name("Ye<97>"));
        assert_ne!(
            typed_type_name("Box<X<u'a'>>"),
            typed_type_name("Box<X<L'a'>>")
        );
        // A literal Petard does not read keeps its prefix, unspaced.
        assert_eq!(canonical_type_name("A<u8 '\\x100'>"), "A<u8 '\\x100'>");
        assert_eq!(canonical_type_name("A<u8'\\x100'>"), "A<u8'\\x100'>");
        assert_eq!(canonical_type_name("A<L'\\x663'>"), "A<1635>");
        // Canonical is a fixed point, odd input included.
        for x in [
            "A<(char)9>",
            "A<'9'>",
            "A<'97'>",
            "A<'\\37777777777'>",
            "&unsigned \u{663}e",
            "Box<long int, 3>",
            "A<int& &>",
            "NT<'a', (char)-1, (unsigned)7>",
            "P1<const volatile n1::X<int>*>",
            "\u{e9}t\u{e9}<long, '\u{e9}'>",
            "A<u8'\\x100'>",
            "Box<A<L'\\Uffffffff'>, (wchar_t)-2>",
            "A<'\\u0663', u'\\U00010000'>",
        ] {
            let once = canonical_type_name(x);
            assert_eq!(canonical_type_name(&once), once, "{x}");
        }
        assert_eq!(canonical_type_name("Box<long int, 3>"), "Box<long,3>");
        assert_eq!(
            canonical_type_name("Box<Box<char, 1> >"),
            "Box<Box<char,1>>"
        );
        assert_eq!(canonical_type_name("P1<const char *>"), "P1<char const*>");
        // Names without template arguments are compared as they are.
        assert!(same_type_spelling("n1::L", "n1::L"));
        assert!(!same_type_spelling("n1::L", "n1:: L"));
    }

    /// Needs g++. A character template argument is not the integer of its code (#718):
    /// `A<'a'>` and `A<97>` of a `template <auto V>` are two classes, each found under its
    /// own spellings with its own size, a name as the DWARF spells it is taken before any
    /// other spelling, and two DWARF names that one request could mean are refused.
    #[test]
    fn template_char_arguments_keep_their_own_class() {
        let src = r#"struct V0 { int v0; };
template <auto V> struct A { int x; };
template <> struct A<'a'> { char big[100]; int x; };
template <> struct A<(char)-1> { char big[200]; int x; };
A<'a'> g2; A<97> g1; A<(char)-1> g3;
template <auto V> struct D { int x; };
template <> struct D<(char)0> { char big[48]; int x; };
D<'\0'> d2; D<0> d1;
template <auto N> struct W : virtual V0 { int w; virtual ~W() {} };
W<'a'> w2; W<97> w1;
int main() { return 0; }
"#;
        for (cc, flags) in cxx_runs(&[
            &["-gdwarf-4"],
            &["-gdwarf-5"],
            &["-gdwarf-4", "-fdebug-types-section"],
        ]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("718-chars-{tag}"));
            fs::write(dir.join("c.cpp"), src).unwrap();
            let mut args = vec!["-std=c++17", "-O0", "-g"];
            args.extend(flags);
            args.extend(["c.cpp", "-o", "c"]);
            compile(&dir, cc, &args);
            let path = dir.join("c");
            let path = path.to_str().unwrap();
            for (asked, size) in [
                ("A<97>", Some(4)),
                ("A< 97 >", Some(4)),
                ("A<'a'>", Some(104)),
                ("A<(char)97>", Some(104)),
                ("A<'\\x61'>", Some(104)),
                ("A<(char)-1>", Some(204)),
                ("A<'\\377'>", Some(204)),
                ("A<'\\xff'>", Some(204)),
                ("A<'\\37777777777'>", Some(204)),
                ("D<0>", Some(4)),
                ("D<'\\0'>", Some(52)),
                ("D<'\\000'>", Some(52)),
                ("D<(char)0>", Some(52)),
                ("W<97>", None),
                ("W<'a'>", None),
                ("W<(char)97>", None),
            ] {
                let (resolved, got, _) =
                    type_layout(path, asked, 0).unwrap_or_else(|e| panic!("{tag}: {asked}: {e}"));
                assert_eq!(
                    canonical_type_name(&resolved),
                    canonical_type_name(asked),
                    "{tag}: {asked} as {resolved}"
                );
                if size.is_some() {
                    assert_eq!(got, size, "{tag}: {asked} as {resolved}");
                }
            }
            // The multi-character literal `'97'` (an int) is no class here, `A<'a'>` least.
            for asked in ["A<'97'>", "A<'12'>"] {
                let got = type_layout(path, asked, 0).map(|(r, n, _)| (r, n));
                assert!(got.is_err(), "{tag}: {asked} as {got:?}");
            }
        }
    }

    /// Needs g++ (clang++ too when installed). A character literal whose code its type
    /// does not hold names no class, not the class of its low byte (#761): `A<'\x161'>`
    /// and `A<'\x+61'>` are not `A<'a'>`, and `A<'\u{663}'>` (a multi-character `int`
    /// in UTF-8) is not `A<'c'>`; the right spellings resolve, a wide literal to its
    /// wide class.
    #[test]
    fn template_char_literal_past_its_type_names_no_class() {
        let src = "template <auto V> struct A { int x; };
template <> struct A<'a'> { char big[100]; int x; };
template <> struct A<'c'> { char big[200]; int x; };
A<'a'> ga; A<'c'> gc; A<97> g97;
template <auto V> struct WA { int x; };
template <> struct WA<L'\u{663}'> { char big[48]; int x; };
WA<L'\u{663}'> gw; WA<99> gw99;
int main() { return 0; }
";
        for (cc, flags) in cxx_runs(&[&["-gdwarf-5"]]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("761-chars-{tag}"));
            fs::write(dir.join("c.cpp"), src).unwrap();
            let mut args = vec!["-std=c++17", "-O0", "-g"];
            args.extend(flags);
            args.extend(["c.cpp", "-o", "c"]);
            compile(&dir, cc, &args);
            let path = dir.join("c");
            let path = path.to_str().unwrap();
            // Each wrong spelling is refused, every one reported at once.
            let taken: Vec<_> = [
                "A<'\\x161'>",
                "A<'\\x+61'>",
                "A<'\\x+63'>",
                "A<'\u{663}'>",
                "A<'\u{e1}'>",
                "WA<'\u{663}'>",
            ]
            .into_iter()
            .filter_map(|asked| {
                let (r, n, _) = type_layout(path, asked, 0).ok()?;
                Some(format!("{asked} as {r} ({n:?})"))
            })
            .collect();
            assert!(taken.is_empty(), "{tag}: {taken:?}");
            let wrong: Vec<_> = [
                ("A<'a'>", 104),
                ("A<'\\x61'>", 104),
                ("A<'\\x0061'>", 104),
                ("A<'\\141'>", 104),
                ("A<(char)97>", 104),
                ("A<'c'>", 204),
                ("A<'\\x63'>", 204),
                ("A<97>", 4),
                ("WA<L'\u{663}'>", 52),
                ("WA<L'\\x663'>", 52),
                ("WA<(wchar_t)1635>", 52),
            ]
            .into_iter()
            .filter_map(|(asked, size)| match type_layout(path, asked, 0) {
                Ok((_, Some(n), _)) if n == size => None,
                got => Some(format!("{asked}: {:?}", got.map(|(r, n, _)| (r, n)))),
            })
            .collect();
            assert!(wrong.is_empty(), "{tag}: {wrong:?}");
        }
    }

    /// Needs g++ (clang++ too when installed). A name alike only once its nested
    /// constants' types are dropped is taken only when the nested class it holds is one
    /// the request names (#773): gcc's `Box<Gi<97> >` (an `int` `Gi<97>` of 104 bytes) is
    /// not `Box<Gi<L'a'>>` when `Gi<L'a'>` is a class of 4 bytes, nor clang's
    /// `Box<Gw<L'a'> >` the `Box<Gw<97>>` of a 4-byte `Gw<97>`; gcc's `Box<Q<-1> >`
    /// classes are told apart by the `Q` each holds, and a cast past 64 bits is read in
    /// its width (`(unsigned __int128)-1`).
    #[test]
    fn template_nested_class_is_the_one_asked_for() {
        let src = "template <auto V> struct Gi { int x; };
template <> struct Gi<97> { char b[100]; int x; };
Gi<97> gi1; Gi<L'a'> gi2; Gi<(short)97> gi3; Gi<97u> gi4; Gi<(char16_t)97> gi5;
template <auto V> struct Gw { int x; };
template <> struct Gw<L'a'> { char b[600]; int x; };
Gw<L'a'> gw1; Gw<97> gw2; Gw<(short)97> gw3;
template <auto V> struct Gu { int x; };
template <> struct Gu<(unsigned)-1> { char b[600]; int x; };
Gu<(unsigned)-1> gu1; Gu<4294967295l> gu2; Gu<-1> gu3;
template <auto V> struct Q { int x; };
template <> struct Q<(long)-1> { char b[400]; int x; };
template <> struct Q<(unsigned long)-1> { char b[500]; int x; };
template <> struct Q<-1> { char b[510]; int x; };
template <> struct Q<(__int128)-1> { char b[600]; int x; };
template <> struct Q<(unsigned __int128)-1> { char b[700]; int x; };
template <auto V> struct Q2 { int x; };
template <> struct Q2<-1> { char b[100]; int x; };
template <wchar_t V> struct W { int x; };
template <> struct W<L'a'> { char b[200]; int x; };
template <int V> struct I { int x; };
template <> struct I<97> { char b[100]; int x; };
I<98> i2;
template <auto A, auto B> struct M { int x; };
template <> struct M<97, 1> { char b[100]; int x; };
M<L'a', 2> m2;
template <auto V> struct G1 { int x; };
template <> struct G1<97> { char b[100]; int x; };
template <class T> struct Box { T t; };
Box<I<97>> bi; Box<Gi<97>> bgi; Box<Box<Box<Gi<97>>>> bgi3;
Box<const Gi<97>> bgc{}; Box<volatile Gi<97>> bgv; Box<M<97, 1>> bm; Box<G1<97>> bg1;
template <class... T> struct Pk { int x; };
template <class T> struct Pk<T> { T t; };
template <auto V> struct Gq { struct N { int x; }; };
template <> struct Gq<97> { struct N { char b[100]; int x; }; };
template <class T> struct Outer { struct Inner { T t; }; };
struct S0 { int x; };
Box<Gi<97>[2]> ba; Box<const Gi<97>[3]> bca{}; Box<Gi<97>*> bp; Box<Box<Box<Gi<97>*>>> bp3;
Pk<Gi<97>> pk; Box<Pk<Gi<97>>> bpk; Gq<97>::N gq; Outer<Gi<97>>::Inner oi;
Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<S0>>>>>>>>>>>>>>>>>> deep18; Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Gi<97>>>>>>>>>>>>>>>>>> deep17; Box<Gw<L'a'>> bgw; Box<Gu<(unsigned)-1>> bgu;
Box<Q<(long)-1>> bq1; Box<Q<(unsigned long)-1>> bq2; Box<Q<-1>> bq3;
Box<Q<(__int128)-1>> bq4; Box<Q<(unsigned __int128)-1>> bq5; Q<(unsigned __int128)-1> q5;
Box<Q2<-1>> bq6; Box<W<L'a'>> bw;
template <auto V> struct Gs { char b[100]; int x; };
Box<Gs<(short)-1>> bgs; Box<Box<Gs<(short)-1>>> bgs2;
template <class A, class B> struct Pr { A a; B b; };
Box<Box<Pr<const int, int>>> bpr{};
template <auto V> struct Gx { int x; };
Box<Box<Gx<L'a'>>> bgx;
template <> struct Gi<(__int128)1 << 100> { char b[200]; int x; };
template <> struct Gi<(unsigned __int128)1 << 100> { char b[300]; int x; };
Gi<(__int128)1 << 100> gh1; Box<Gi<(__int128)1 << 100>> bgh1;
Gi<(unsigned __int128)1 << 100> gh2; Box<Gi<(unsigned __int128)1 << 100>> bgh2;
Box<Box<Gi<(__int128)1 << 100>>> bgh3;
template <> struct Gi<(__int128)((unsigned __int128)1 << 127)> { char b[400]; int x; };
Gi<(__int128)((unsigned __int128)1 << 127)> gm1; Box<Gi<(__int128)((unsigned __int128)1 << 127)>> bgm1;
Box<Box<Gi<(__int128)((unsigned __int128)1 << 127)>>> bgm2;
int main() { return 0; }
";
        // (request, size; 0 when no class is so named).
        let asked: &[(&str, u64)] = &[
            ("Box<Gi<97>>", 104),
            // Held as `(short)-1` (clang) or `-1` (gcc), the only `Gs` there.
            ("Box<Gs<-1>>", 104),
            ("Box<Box<Gs<-1>>>", 104),
            ("Box<Box<Pr<int const, int>>>", 8),
            // 128-bit constants: gcc names them in hex, clang in decimal; the DWARF
            // holds their 16 bytes.
            ("Gi<(__int128)0x10000000000000000000000000>", 204),
            ("Gi<(unsigned __int128)0x10000000000000000000000000>", 304),
            ("Box<Gi<(__int128)0x10000000000000000000000000>>", 204),
            ("Box<Gi<(__int128)1267650600228229401496703205376>>", 204),
            ("Box<Gi<1267650600228229401496703205376>>", 204),
            ("Box<Gi<(unsigned __int128)1267650600228229401496703205376>>", 304),
            ("Box<Box<Gi<(__int128)0x10000000000000000000000000>>>", 204),
            ("Box<Box<Gi<1267650600228229401496703205376>>>", 204),
            // `__int128`'s least value, whose magnitude is past `__int128`.
            ("Gi<(__int128)-170141183460469231731687303715884105728>", 404),
            ("Gi<(__int128)-0x80000000000000000000000000000000>", 404),
            ("Box<Gi<(__int128)-170141183460469231731687303715884105728>>", 404),
            ("Box<Gi<(__int128)-02000000000000000000000000000000000000000000>>", 404),
            (
                "Box<Box<Gi<(__int128)-170141183460469231731687303715884105728>>>",
                404,
            ),
            ("Box<Gw<L'a'>>", 604),
            ("Box<Gw<(wchar_t)97>>", 604),
            ("Box<Gu<(unsigned)-1>>", 604),
            ("Box<Gu<4294967295u>>", 604),
            ("Box<Q<(long)-1>>", 404),
            ("Box<Q<-1L>>", 404),
            ("Box<Q<(unsigned long)-1>>", 504),
            ("Box<Q<(__int128)-1>>", 604),
            ("Box<Q<(unsigned __int128)-1>>", 704),
            (
                "Box<Q<(unsigned __int128)340282366920938463463374607431768211455>>",
                704,
            ),
            (
                "Q<(unsigned __int128)340282366920938463463374607431768211455>",
                704,
            ),
            ("Box<Q2<-1>>", 104),
            // gcc names the `long`, `int` and `__int128` -1 holders alike: each holds
            // its own `Q`, and an untyped `-1` is the `int` one.
            ("Box<Q<-1>>", 516),
            ("Box<Q<(int)-1>>", 516),
            ("Box<W<L'a'>>", 204),
            // Arrays, pointers, packs and scopes spelled as the DWARF names them, and a
            // name spelled alike any number of classes deep.
            ("Box<Gi<97>[2]>", 208),
            ("Box<const Gi<97>[3]>", 312),
            ("Box<Gi<97>*>", 8),
            ("Box<Box<Box<Gi<97>*>>>", 8),
            ("Pk<Gi<97>>", 104),
            ("Box<Pk<Gi<97>>>", 104),
            ("Gq<97>::N", 104),
            ("Outer<Gi<97>>::Inner", 104),
            ("Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<S0>>>>>>>>>>>>>>>>>>", 4),
            ("Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Box<Gi<97>>>>>>>>>>>>>>>>>>", 104),
            // An integer cast to an integer type of the held constant's value, as
            // before #773.
            ("Box<I<(short)97>>", 104),
            ("Box<Box<Box<Gi<97>>>>", 104),
            ("Box<const Gi<97>>", 104),
            ("Box<volatile Gi<97>>", 104),
            ("Box<M<97, 1>>", 104),
            ("Box<G1<97>>", 104),
            // DWARF does not tell a `template <int V>` from a `template <auto V>`: a
            // character constant is not taken for the held `int` (nor `char16_t` for
            // `wchar_t`), whether or not another instance shows the template's kind.
            ("Box<I<L'a'>>", 0),
            ("Box<I<u'a'>>", 0),
            ("Box<W<u'a'>>", 0),
            ("Box<G1<L'a'>>", 0),
            ("Box<G1<(wchar_t)97>>", 0),
            ("Box<M<L'a', 1>>", 0),
            // Any number of class arguments deep, and through `const` / `volatile`.
            ("Box<Box<Gi<L'a'>>>", 0),
            ("Box<Box<Box<Gi<L'a'>>>>", 0),
            ("Box<const Gi<L'a'>>", 0),
            ("Box<const Gi<(wchar_t)97>>", 0),
            ("Box<volatile Gi<L'a'>>", 0),
            // Spelled otherwise where the DWARF cannot show the difference: an array's
            // or pointer's element, a pack, a scope's arguments.
            // gcc's `Box<Box<Gx<97> > >` holds a `wchar_t`, not the `int` asked for.
            ("Box<Box<Gx<(int)97>>>", 0),
            ("Box<Gi<L'a'>[2]>", 0),
            ("Box<const Gi<L'a'>[3]>", 0),
            ("Box<Gi<u'a'>[2]>", 0),
            ("Box<Gi<L'a'>*>", 0),
            ("Box<Box<Box<Gi<L'a'>*>>>", 0),
            ("Pk<Gi<L'a'>>", 0),
            ("Box<Pk<Gi<L'a'>>>", 0),
            ("Gq<L'a'>::N", 0),
            ("Outer<Gi<L'a'>>::Inner", 0),
            ("Box<Gi<L'a'>>", 0),
            ("Box<Gi<(wchar_t)97>>", 0),
            ("Box<Gi<u'a'>>", 0),
            ("Box<Gi<(char16_t)97>>", 0),
            ("Box<Gi<(short)97>>", 0),
            ("Box<Gi<97u>>", 0),
            // No `Gi<97l>` is defined, and `Gi<L'a'>` shows `Gi` takes any type.
            ("Box<Gi<97l>>", 0),
            ("Box<Gw<97>>", 0),
            ("Box<Gw<(int)97>>", 0),
            ("Box<Gw<(short)97>>", 0),
            ("Box<Gw<u'a'>>", 0),
            ("Box<Gu<(char32_t)-1>>", 0),
            ("Box<Gu<-1>>", 0),
            ("Box<Gu<4294967295l>>", 0),
            ("Box<Q<(unsigned long long)-1>>", 0),
            ("Box<Q2<(unsigned __int128)-1>>", 0),
            ("Box<Q2<(unsigned long)-1>>", 0),
        ];
        for (cc, flags) in cxx_runs(&[&["-gdwarf-4"], &["-gdwarf-5"]]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("773-nested-{tag}"));
            fs::write(dir.join("g.cpp"), src).unwrap();
            let mut args = vec!["-std=c++20", "-O0", "-g", "-w"];
            args.extend(flags);
            args.extend(["g.cpp", "-o", "g"]);
            compile(&dir, cc, &args);
            let path = dir.join("g");
            let path = path.to_str().unwrap();
            let wrong: Vec<_> = asked
                .iter()
                .filter_map(|&(asked, size)| match type_layout(path, asked, 0) {
                    Ok((_, Some(n), _)) if n == size => None,
                    Err(_) if size == 0 => None,
                    got => Some(format!("{asked}: {:?}", got.map(|(r, n, _)| (r, n)))),
                })
                .collect();
            assert!(wrong.is_empty(), "{tag}: {wrong:?}");
        }
    }

    /// Needs g++ (clang++ too when installed). A nested constant template argument
    /// written with a type keeps it (#773): a cast is read in its type's width
    /// (`Box<Ya<(char16_t)-1>>` is gcc's `Box<Ya<65535> >`, never its `Box<Ya<-1> >`),
    /// and clang, which names `Box<Ye<97> >` and `Box<Ye<L'a'> >` apart, has each found
    /// by its own spelling. Where gcc names two classes alike (`Box<Ye<97> >` for both),
    /// the request is refused there, never answered with one of them.
    #[test]
    fn template_nested_constants_keep_their_type() {
        let src = "template <auto V> struct Ya { int x; };
template <> struct Ya<-1> { char b[100]; int x; };
template <> struct Ya<(char16_t)-1> { char b[300]; int x; };
template <auto V> struct Yb { int x; };
template <> struct Yb<-1> { char b[100]; int x; };
template <> struct Yb<(unsigned)-1> { char b[600]; int x; };
template <auto V> struct Yc { int x; };
template <> struct Yc<-1> { char b[100]; int x; };
template <> struct Yc<(char8_t)-1> { char b[500]; int x; };
template <auto V> struct Yd { int x; };
template <> struct Yd<-1> { char b[100]; int x; };
template <> struct Yd<(char32_t)-1> { char b[400]; int x; };
template <auto V> struct Ye { int x; };
template <> struct Ye<97> { char b[100]; int x; };
template <> struct Ye<L'a'> { char b[600]; int x; };
template <auto V> struct Yf { int x; };
template <> struct Yf<1635> { char b[100]; int x; };
template <> struct Yf<u'\\x663'> { char b[1200]; int x; };
template <auto V> struct Yg { int x; };
template <> struct Yg<-1> { char b[100]; int x; };
template <> struct Yg<(short)-1> { char b[900]; int x; };
template <auto V> struct Yh { int x; };
template <> struct Yh<-1> { char b[100]; int x; };
template <> struct Yh<(wchar_t)-1> { char b[200]; int x; };
template <wchar_t V> struct W { int x; };
template <> struct W<L'a'> { char b[200]; int x; };
template <class T> struct Box { T t; };
Box<Ya<-1>> a1; Box<Ya<(char16_t)-1>> a2; Box<Yb<-1>> b1; Box<Yb<(unsigned)-1>> b2;
Box<Yc<-1>> c1; Box<Yc<(char8_t)-1>> c2; Box<Yd<-1>> d1; Box<Yd<(char32_t)-1>> d2;
Box<Ye<97>> e1; Box<Ye<L'a'>> e2; Box<Yf<1635>> f1; Box<Yf<u'\\x663'>> f2;
Box<Yg<-1>> g1; Box<Yg<(short)-1>> g2; Box<Yh<-1>> h1; Box<Yh<(wchar_t)-1>> h2;
Box<W<L'a'>> w1; Ya<(char16_t)-1> ta; Yg<(short)-1> tg;
int main() { return 0; }
";
        // (request, size, whether gcc's names tell it apart).
        let asked: &[(&str, u64, bool)] = &[
            ("Box<Ya<-1>>", 104, true),
            ("Box<Ya<(char16_t)-1>>", 304, true),
            ("Box<Ya<(char16_t)65535>>", 304, true),
            ("Box<Ya<u'\\uffff'>>", 304, true),
            ("Box<Ya<u'\\uffff'> >", 304, true),
            ("Box<Yb<-1>>", 104, true),
            ("Box<Yb<(unsigned)-1>>", 604, true),
            ("Box<Yb<(unsigned int)4294967295>>", 604, true),
            ("Box<Yb<4294967295u>>", 604, true),
            ("Box<Yc<-1>>", 104, true),
            ("Box<Yc<(char8_t)-1>>", 504, true),
            ("Box<Yc<(char8_t)255>>", 504, true),
            ("Box<Yc<u8'\\xff'>>", 504, true),
            ("Box<Yd<-1>>", 104, true),
            ("Box<Yd<(char32_t)-1>>", 404, true),
            ("Box<Yd<(char32_t)4294967295>>", 404, true),
            ("Box<Yd<U'\\Uffffffff'>>", 404, true),
            ("Box<Ye<97>>", 104, false),
            ("Box<Ye<(int)97>>", 104, false),
            ("Box<Ye<L'a'>>", 604, false),
            ("Box<Ye<L'\\x61'>>", 604, false),
            ("Box<Ye<(wchar_t)97>>", 604, false),
            ("Box<Ye<0x61>>", 104, false),
            ("Ye<0x61>", 104, false),
            ("Box<Yf<1635>>", 104, false),
            ("Box<Yf<u'\\x663'>>", 1204, false),
            ("Box<Yf<u'\\u0663'>>", 1204, false),
            ("Box<Yf<(char16_t)1635>>", 1204, false),
            ("Box<Yg<-1>>", 104, false),
            ("Box<Yg<(short)-1>>", 904, false),
            ("Box<Yg<(short)65535>>", 904, false),
            ("Box<Yh<-1>>", 104, false),
            ("Box<Yh<(wchar_t)-1>>", 204, false),
            ("Box<Yh<L'\\Uffffffff'>>", 204, false),
            ("Box<Yh<(wchar_t)4294967295>>", 204, false),
            ("Box<W<L'a'>>", 204, true),
            // Not `Box<W<97>>`: clang's `Box<W<L'a'> >` holds a `wchar_t`, and DWARF does
            // not say an untyped `97` converts to it (a `template <auto V>` would not).
            ("Ya<(char16_t)-1>", 304, true),
            ("Ya<u'\\uffff'>", 304, true),
            ("Yg<(short)65535>", 904, true),
        ];
        for (cc, flags) in cxx_runs(&[&["-gdwarf-4"], &["-gdwarf-5"]]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("773-typed-{tag}"));
            fs::write(dir.join("y.cpp"), src).unwrap();
            let mut args = vec!["-std=c++20", "-O0", "-g"];
            args.extend(flags);
            args.extend(["y.cpp", "-o", "y"]);
            compile(&dir, cc, &args);
            let path = dir.join("y");
            let path = path.to_str().unwrap();
            let wrong: Vec<_> = asked
                .iter()
                .filter_map(|&(asked, size, gcc_apart)| {
                    match (type_layout(path, asked, 0), cc == "g++" && !gcc_apart) {
                        (Ok((_, Some(n), _)), _) if n == size => None,
                        (Err(e), true) if e.to_string().contains("different types") => None,
                        (got, _) => Some(format!("{asked}: {:?}", got.map(|(r, n, _)| (r, n)))),
                    }
                })
                .collect();
            assert!(wrong.is_empty(), "{tag}: {wrong:?}");
        }
    }

    /// Needs g++ (clang++ too when installed). Wide character template arguments are
    /// read whichever way they are written (#773): clang names them with universal
    /// character names (`A<L'٣'>`, `A<L'\Uffffffff'>` for `(wchar_t)-1`), gcc as
    /// integers (`Box<A<1635> >`), and a wide octal escape may pass `\377`. So a class
    /// nested in a template argument, `Box<A<L'\x663'>>`, resolves under both.
    #[test]
    fn template_wide_char_literals_resolve_nested() {
        let src = "template <auto V> struct A { int x; };
template <class T> struct Box { T t; };
template <> struct A<L'\\x663'> { char big[100]; int x; };
template <> struct A<(wchar_t)-1> { char big[200]; int x; };
template <> struct A<U'\\x10ffff'> { char big[300]; int x; };
template <> struct A<u'\\xd800'> { char big[400]; int x; };
template <> struct A<L'\\777'> { char big[500]; int x; };
template <> struct A<u'\\777'> { char big[600]; int x; };
A<1> g1; A<u'\\777'> gu;
Box<A<L'\\x663'>> b1; Box<A<(wchar_t)-1>> b2; Box<A<U'\\x10ffff'>> b3;
Box<A<u'\\xd800'>> b4; Box<A<L'\\777'>> b5;
int main() { return 0; }
";
        for (cc, flags) in cxx_runs(&[&["-gdwarf-5"]]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("773-wide-{tag}"));
            fs::write(dir.join("w.cpp"), src).unwrap();
            let mut args = vec!["-std=c++17", "-O0", "-g"];
            args.extend(flags);
            args.extend(["w.cpp", "-o", "w"]);
            compile(&dir, cc, &args);
            let path = dir.join("w");
            let path = path.to_str().unwrap();
            let wrong: Vec<_> = [
                ("Box<A<L'\\x663'>>", 104),
                ("Box<A<L'\\u0663'>>", 104),
                ("Box<A<L'\u{663}'>>", 104),
                ("Box<A<(wchar_t)1635>>", 104),
                ("Box<A<(wchar_t)-1>>", 204),
                ("Box<A<L'\\Uffffffff'>>", 204),
                ("Box<A<L'\\xffffffff'>>", 204),
                ("Box<A<U'\\U0010ffff'>>", 304),
                ("Box<A<U'\\x10ffff'>>", 304),
                ("Box<A<u'\\ud800'>>", 404),
                ("Box<A<u'\\xd800'>>", 404),
                ("Box<A<L'\\777'>>", 504),
                ("Box<A<L'\\u01ff'>>", 504),
                ("Box<A<(wchar_t)511>>", 504),
                ("A<L'\\u0663'>", 104),
                ("A<L'\\Uffffffff'>", 204),
                ("A<U'\\U0010ffff'>", 304),
                ("A<u'\\ud800'>", 404),
                ("A<L'\\777'>", 504),
                ("A<L'\\u01ff'>", 504),
                ("A<u'\\777'>", 604),
                ("A<u'\\u01ff'>", 604),
            ]
            .into_iter()
            .filter_map(|(asked, size)| match type_layout(path, asked, 0) {
                Ok((_, Some(n), _)) if n == size => None,
                got => Some(format!("{asked}: {:?}", got.map(|(r, n, _)| (r, n)))),
            })
            .collect();
            assert!(wrong.is_empty(), "{tag}: {wrong:?}");
            // A code its type does not hold names no class.
            let taken: Vec<_> = ["A<u'\\U00010663'>", "Box<A<'\\u0663'>>", "A<u8'\\777'>"]
                .into_iter()
                .filter_map(|asked| {
                    let (r, n, _) = type_layout(path, asked, 0).ok()?;
                    Some(format!("{asked} as {r} ({n:?})"))
                })
                .collect();
            assert!(taken.is_empty(), "{tag}: {taken:?}");
        }
    }

    /// A constant template argument carries the type its spelling gives (#757), so the
    /// classes gcc names alike (`A<97>` for an `int`, a `short` and a `signed char` 97)
    /// can be asked for one by one, and RTTI names match DWARF ones with the type.
    #[test]
    fn template_literal_arguments_carry_their_type() {
        let lit = |raw: &str| literal_arg(raw).map(|l| (l.ty, l.value));
        let typed = |t: &str, v: i128| Some((Some(t.to_string()), v));
        assert_eq!(lit("97"), Some((None, 97)));
        assert_eq!(lit(" 0x61 "), Some((None, 97)));
        assert_eq!(lit("-1"), Some((None, -1)));
        assert_eq!(lit("(short)97"), typed("short", 97));
        assert_eq!(lit("(short int) 97"), typed("short", 97));
        assert_eq!(lit("(signed char)-1"), typed("signed char", -1));
        assert_eq!(lit("(long unsigned int)7"), typed("unsigned long", 7));
        assert_eq!(lit("(int)97"), typed("int", 97));
        assert_eq!(lit("97u"), typed("unsigned int", 97));
        assert_eq!(lit("97U"), typed("unsigned int", 97));
        assert_eq!(lit("97l"), typed("long", 97));
        assert_eq!(lit("97ul"), typed("unsigned long", 97));
        assert_eq!(lit("97LL"), typed("long long", 97));
        assert_eq!(lit("'a'"), typed("char", 97));
        assert_eq!(lit("(signed char)'a'"), typed("signed char", 97));
        assert_eq!(lit("L'a'"), typed("wchar_t", 97));
        assert_eq!(lit("u'a'"), typed("char16_t", 97));
        assert_eq!(lit("U'a'"), typed("char32_t", 97));
        assert_eq!(lit("u8'a'"), typed("char8_t", 97));
        assert_eq!(lit("(char)97"), typed("char", 97));
        assert_eq!(lit("(wchar_t)97"), typed("wchar_t", 97));
        assert_eq!(lit("true"), typed("bool", 1));
        // `__int128`'s least value, in each base; its magnitude alone is past it.
        for least in [
            "(__int128)-170141183460469231731687303715884105728".to_string(),
            "(__int128)-0x80000000000000000000000000000000".to_string(),
            "(__int128)-02000000000000000000000000000000000000000000".to_string(),
            format!("(__int128)-0b1{}", "0".repeat(127)),
        ] {
            assert_eq!(lit(&least), typed("__int128", i128::MIN), "{least}");
        }
        assert_eq!(
            lit("(__int128)170141183460469231731687303715884105728"),
            None
        );
        for other in ["int", "'97'", "(E)1", "E1", "&g", "x::y", "1.5", ""] {
            assert_eq!(lit(other), None, "{other}");
        }
        // A code its type does not hold is no literal of it, not its low byte (#761);
        // a wide literal holds a wide code.
        assert_eq!(lit("'\\x61'"), typed("char", 97));
        assert_eq!(lit("'\\xff'"), typed("char", 255));
        for other in [
            "'\\x161'",
            "'\\x+61'",
            "'\\x-1'",
            "'\\x'",
            "'\u{663}'",
            "'\u{e9}'",
            "u8'\u{e9}'",
            "u8'\\x161'",
            "u'\\x10000'",
            "u'\u{1f600}'",
        ] {
            assert_eq!(lit(other), None, "{other}");
        }
        assert_eq!(lit("L'\u{663}'"), typed("wchar_t", 0x663));
        assert_eq!(lit("u'\u{663}'"), typed("char16_t", 0x663));
        assert_eq!(lit("U'\\x1f600'"), typed("char32_t", 0x1f600));
        assert_eq!(lit("L'\\x161'"), typed("wchar_t", 0x161));
        // Universal character names and wide octal escapes (#773), each as clang
        // writes a wide code: past Unicode and surrogates included.
        for (raw, ty, code) in [
            ("u'\\u0663'", "char16_t", 0x663),
            ("u'\\x663'", "char16_t", 0x663),
            ("u'\u{663}'", "char16_t", 0x663),
            ("L'\\u0663'", "wchar_t", 0x663),
            ("L'\\777'", "wchar_t", 511),
            ("(wchar_t)511", "wchar_t", 511),
            ("u'\\777'", "char16_t", 511),
            ("U'\\U0010ffff'", "char32_t", 0x10ffff),
            ("U'\\x10ffff'", "char32_t", 0x10ffff),
            ("U'\\U00110000'", "char32_t", 0x110000),
            ("L'\\Uffffffff'", "wchar_t", 0xffff_ffff),
            ("u'\\ud800'", "char16_t", 0xd800),
            ("'\\u0061'", "char", 97),
            ("'\\U00000061'", "char", 97),
            ("u8'\\u0061'", "char8_t", 97),
        ] {
            assert_eq!(lit(raw), typed(ty, code), "{raw}");
        }
        for other in [
            "'\\u0663'",
            "'\\u00e9'",
            "u8'\\u00e9'",
            "u'\\U00010000'",
            "'\\u61'",
            "'\\U0061'",
            "'\\u'",
            "'\\uzzzz'",
            "'\\u+663'",
            "u'\\u06633'",
            "'\\777'",
            "u8'\\777'",
            "L'\\7777'",
            "L'\\37777777777'",
        ] {
            assert_eq!(lit(other), None, "{other}");
        }
        assert_eq!(wrap_to(255, 8, true), -1);
        assert_eq!(wrap_to(-1, 8, false), 255);
        assert_eq!(wrap_to(-1, 32, false), 4_294_967_295);
        assert_eq!(
            template_split("n1::A<97, Box<int, 2> >"),
            Some(("n1::A", vec!["97", "Box<int, 2>"]))
        );
        assert_eq!(
            template_split("A<1>::B<'>', F<void(int, int)>>"),
            Some(("A<1>::B", vec!["'>'", "F<void(int, int)>"]))
        );
        assert_eq!(template_split("T<>"), Some(("T", vec![])));
        assert_eq!(template_split("A<1>::In"), None);
        assert_eq!(template_split("L"), None);
        assert_eq!(last_component("n1::A<x::y>"), "A<x::y>");
        assert_eq!(outside_arguments("n1::A<x::y>::B"), "n1::A::B");
        for (rtti, key) in [
            ("A<97>", "A<(int)97>"),
            ("A<(short)97>", "A<(short)97>"),
            ("A<(signed char)97>", "A<(signed char)97>"),
            ("A<(char)97>", "A<(char)97>"),
            ("A<(wchar_t)97>", "A<(wchar_t)97>"),
            ("B<1u>", "B<(unsigned int)1>"),
            ("A<97ul>", "A<(unsigned long)97>"),
            ("NT<(char)97, true>", "NT<(char)97,true>"),
            ("TB<long, 2>", "TB<long,(int)2>"),
            ("n1::Box<Box<char, 1> >", "n1::Box<Box<char,1>>"),
            ("n1::L", "n1::L"),
            ("n1::Box<int, 1>::In", "n1::Box<int,1>::In"),
        ] {
            assert_eq!(rtti_class_key(rtti), key, "{rtti}");
        }
        // A request's typed literal must meet the parameter's type; an untyped one any.
        let req = |n: &'static str| {
            let (h, a) = template_split(n).unwrap();
            (h, a.into_iter().map(name_arg).collect::<Vec<_>>())
        };
        let die = |ty: &str, value: i128, bits: u32, signed: bool| {
            (
                "A",
                vec![TemplateArg::Literal(Literal {
                    ty: Some(ty.to_string()),
                    value,
                    bits: Some((bits, signed)),
                })],
            )
        };
        let short97 = die("short", 97, 16, true);
        let sc_m1 = die("signed char", -1, 8, true);
        let uc255 = die("unsigned char", 255, 8, false);
        assert!(asks_for(&req("A<97>"), &short97));
        assert!(asks_for(&req("A<(short)97>"), &short97));
        assert!(asks_for(&req("A<(short int)0x61>"), &short97));
        assert!(!asks_for(&req("A<(int)97>"), &short97));
        assert!(!asks_for(&req("A<'a'>"), &short97));
        assert!(asks_for(&req("A<-1>"), &sc_m1));
        assert!(asks_for(&req("A<(signed char)255>"), &sc_m1));
        assert!(!asks_for(&req("A<255>"), &sc_m1));
        assert!(asks_for(&req("A<255>"), &uc255));
        assert!(!asks_for(&req("A<-1>"), &uc255));
        assert!(!asks_for(&req("B<97>"), &short97));
        assert!(!asks_for(&req("A<97, 1>"), &short97));
        // A `char` 'a' or 'c' is not asked for by a code wider than a `char` (#761).
        let char97 = die("char", 97, 8, true);
        let char99 = die("char", 99, 8, true);
        assert!(asks_for(&req("A<'a'>"), &char97));
        assert!(asks_for(&req("A<'\\x61'>"), &char97));
        assert!(asks_for(&req("A<'\\141'>"), &char97));
        assert!(asks_for(&req("A<(char)97>"), &char97));
        assert!(asks_for(&req("A<'c'>"), &char99));
        assert!(!asks_for(&req("A<'\\x161'>"), &char97));
        assert!(!asks_for(&req("A<'\\x+61'>"), &char97));
        assert!(!asks_for(&req("A<'\u{663}'>"), &char99));
    }

    /// Needs gcc and g++ (clang and clang++ too when installed). One class written by
    /// different producers or DWARF versions is one class (#757): gcc 5's
    /// `DW_AT_data_bit_offset`, gcc 4's `DW_AT_bit_offset` and clang's storage unit and
    /// bit offset place a bitfield alike, and gcc's `_vptr.D` is clang's `_vptr$D`. Two
    /// different `node`s are refused, each listed with the unit defining it; `::Config`
    /// is the global class, not `n1::Config`. The file's name index is kept.
    #[test]
    fn one_class_from_mixed_producers_is_one_class() {
        let c1 = r#"struct same { int a; unsigned b:3, c:5; unsigned long long d:33; } __attribute__((packed));
struct same s1;
struct node { int a; long b; } n1;
int other(void);
int main(void) { return s1.a + n1.a + other(); }
"#;
        let c2 = r#"struct same { int a; unsigned b:3, c:5; unsigned long long d:33; } __attribute__((packed));
struct same s2;
struct node { long x[5]; } n2;
int other(void) { return s2.a + (int)n2.x[0]; }
"#;
        // Alike in both units: a base and a member written through a typedef (gcc names
        // the class, clang the typedef), and `std::vector`'s `_Vector_impl`, whose base
        // clang names `_Tp_alloc_type`.
        let shared = r#"#include <memory>
#include <optional>
#include <tuple>
#include <vector>
struct same { int a; unsigned b:3, c:5; unsigned long long d:33; } __attribute__((packed));
struct D { virtual ~D() {} int v; unsigned f:7; };
struct Base { int b; };
using Alias = Base;
struct S : Alias { int x; };
template <class T> struct TB { T b; };
template <class T> struct TD { typedef TB<T> B; struct In : B { int x; }; };
namespace a { struct P { int v; }; }
namespace b { struct P { int v; }; }
"#;
        let p1 = format!(
            "{shared}{}",
            r#"struct Config { int g; };
namespace n1 { struct Config { long x[3]; }; }
struct M { Alias m; int y; };
struct VP { int _vptr_a; };
struct FP { int (*f)(int); };
struct HP { a::P p; };
same s1; D d1; Config c1; n1::Config nc1; S t1; TD<int>::In td1; std::vector<int> v1;
M m1; VP vp1; FP fp1; HP hp1; std::optional<int> o1; std::tuple<int, double, char> tu1;
std::unique_ptr<int> up1; std::allocator<int> al1;
int other();
int main() { return s1.a + d1.v + c1.g + (int)nc1.x[0] + t1.x + td1.x + m1.y + other(); }
"#
        );
        let p2 = format!(
            "{shared}{}",
            r#"struct M { Base m; int y; };
struct VP { int _vptr_b; };
struct FP { int (*f)(long); };
struct HP { b::P p; };
same s2; D d2; S t2; TD<int>::In td2; std::vector<int> v2; M m2; VP vp2; FP fp2; HP hp2;
std::optional<int> o2; std::tuple<int, double, char> tu2; std::unique_ptr<int> up2;
std::allocator<int> al2;
int other() { return s2.a + d2.v + t2.x + td2.x + m2.y; }
"#
        );
        let have = |cc: &str| {
            std::process::Command::new(cc)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let mut c_runs = vec![
            ("gcc", "-gdwarf-4", "gcc", "-gdwarf-5"),
            ("gcc", "-gdwarf-5", "gcc", "-gdwarf-4"),
        ];
        let mut cpp_runs = vec![
            ("g++", "-gdwarf-4", "g++", "-gdwarf-5"),
            ("g++", "-gdwarf-5", "g++", "-gdwarf-4 -fdebug-types-section"),
        ];
        if have("clang") {
            c_runs.extend([
                ("gcc", "-gdwarf-5", "clang", "-gdwarf-5"),
                ("gcc", "-gdwarf-4", "clang", "-gdwarf-4"),
                ("clang", "-gdwarf-4", "gcc", "-gdwarf-5"),
            ]);
        }
        if have("clang++") {
            cpp_runs.extend([
                ("g++", "-gdwarf-5", "clang++", "-gdwarf-5"),
                ("clang++", "-gdwarf-4", "g++", "-gdwarf-5"),
            ]);
        }
        let build = |tag: &str, ext: &str, a: &str, b: &str, run: (&str, &str, &str, &str)| {
            let dir = crate::review::test_support::scratch(&format!("757-mixed-{tag}"));
            fs::write(dir.join(format!("u1.{ext}")), a).unwrap();
            fs::write(dir.join(format!("u2.{ext}")), b).unwrap();
            for (cc, flags, file) in [(run.0, run.1, "u1"), (run.2, run.3, "u2")] {
                let mut args = vec!["-O0", "-g", "-c"];
                if ext == "cpp" {
                    args.push("-std=c++17");
                }
                args.extend(flags.split(' '));
                let src = format!("{file}.{ext}");
                let obj = format!("{file}.o");
                args.extend([src.as_str(), "-o", obj.as_str()]);
                compile(&dir, cc, &args);
            }
            let link = if ext == "c" { "gcc" } else { "g++" };
            compile(&dir, link, &["u1.o", "u2.o", "-o", "m"]);
            // Old enough that its identity is known, so the name index is built.
            std::thread::sleep(std::time::Duration::from_millis(50));
            dir.join("m").to_str().unwrap().to_string()
        };
        let refused = |path: &str, asked: &str, listed: &[&str]| {
            let e = type_layout(path, asked, 0).map(|(r, n, _)| (r, n));
            let e = e.expect_err(asked).to_string();
            assert!(e.contains("different types"), "{asked}: {e}");
            for l in listed {
                assert!(e.contains(l), "{asked}: {l} in {e}");
            }
        };
        for (i, run) in c_runs.into_iter().enumerate() {
            let tag = format!("c{i}");
            let path = build(&tag, "c", c1, c2, run);
            let (_, size, members) =
                type_layout(&path, "same", 0).unwrap_or_else(|e| panic!("{run:?}: {e}"));
            assert_eq!(size, Some(10), "{run:?}");
            assert_eq!(members.len(), 4, "{run:?}");
            refused(
                &path,
                "node",
                &["node (16 bytes, from u1.c)", "node (40 bytes, from u2.c)"],
            );
            assert!(!TYPE_NAME_INDEXES.of_path(&path).is_empty(), "{run:?}");
        }
        for (i, run) in cpp_runs.into_iter().enumerate() {
            let tag = format!("cpp{i}");
            let path = build(&tag, "cpp", &p1, &p2, run);
            for (asked, size) in [
                ("same", 10),
                ("D", 16),
                ("::Config", 4),
                ("n1::Config", 24),
                ("S", 8),
                ("TD<int>::In", 8),
                ("M", 8),
                (
                    "std::_Vector_base<int, std::allocator<int> >::_Vector_impl",
                    24,
                ),
                // gcc writes no `bool` value parameter for `_Storage<int, true>`, nor
                // the parameters clang writes for these.
                ("std::_Optional_payload_base<int>::_Storage<int, true>", 4),
                ("std::allocator<int>", 1),
                ("std::tuple<int, double, char>", 24),
                (
                    "std::__uniq_ptr_data<int, std::default_delete<int>, true, true>",
                    8,
                ),
            ] {
                let (_, got, _) = type_layout(&path, asked, 0)
                    .unwrap_or_else(|e| panic!("{run:?}: {asked}: {e}"));
                assert_eq!(got, Some(size), "{run:?}: {asked}");
            }
            refused(
                &path,
                "Config",
                &["n1::Config (24 bytes)", "Config (4 bytes)"],
            );
            // Alike in size and member names, but not one class: a member named like a
            // vptr, a function pointer's parameter, a member's class's scope.
            for (asked, size) in [("VP", 4), ("FP", 8), ("HP", 4)] {
                refused(
                    &path,
                    asked,
                    &[
                        format!("{asked} ({size} bytes, from u1.cpp)").as_str(),
                        "cannot be selected by name",
                    ],
                );
            }
            with_dwarf(&path, |dwarf| {
                assert_eq!(class_size_named(dwarf, "same"), Some(10), "{run:?}");
                assert_eq!(class_size_named(dwarf, "D"), Some(16), "{run:?}");
                assert_eq!(class_size_named(dwarf, "S"), Some(8), "{run:?}");
                assert_eq!(class_size_named(dwarf, "M"), Some(8), "{run:?}");
                assert_eq!(class_size_named(dwarf, "HP"), None, "{run:?}");
                Ok(Some(()))
            })
            .unwrap();
        }
    }

    /// The entries a `type_layout` refusal lists: each name as shown and its size.
    fn refusal_listing(e: &str) -> Vec<(String, String)> {
        let list = e
            .split_once("in the DWARF: ")
            .and_then(|(_, rest)| rest.split_once(". Ask"))
            .map(|(list, _)| list)
            .unwrap_or_else(|| panic!("no listing in {e}"));
        let mut out = Vec::new();
        let mut rest = list;
        while !rest.is_empty() {
            // An entry's name ends at the ` (N bytes` after it.
            let at = (0..rest.len())
                .filter(|&i| rest.is_char_boundary(i))
                .find(|&i| {
                    rest[i..].starts_with(" (")
                        && rest[i + 2..].starts_with(|c: char| c.is_ascii_digit())
                })
                .unwrap_or_else(|| panic!("entry in {rest}"));
            let close = at + rest[at..].find(')').unwrap();
            let size = rest[at + 2..close].split(',').next().unwrap().to_string();
            out.push((rest[..at].to_string(), size));
            rest = rest[close + 1..].trim_start_matches(", ");
        }
        out
    }

    /// Asks `type_layout` for `asked`, which must be refused, and each name the refusal
    /// lists back (but those listed with their unit, which no name can select): each
    /// must lay out its entry, with the size listed. Returns the names listed.
    fn listing_round_trips(path: &str, asked: &str, ctx: &str) -> Vec<String> {
        let e = type_layout(path, asked, 0)
            .map(|(_, n, _)| n)
            .expect_err(asked)
            .to_string();
        let listed = refusal_listing(&e);
        for (name, size) in &listed {
            if size.contains("from ") || e.contains(&format!("{name} ({size}, from")) {
                continue;
            }
            let (_, got, _) = type_layout(path, name, 0)
                .unwrap_or_else(|e| panic!("{ctx}: {asked}: listed {name}: {e}"));
            assert_eq!(
                got.map(|g| format!("{g} bytes")).as_deref(),
                Some(size.as_str()),
                "{ctx}: {asked}: {name}"
            );
        }
        listed.into_iter().map(|(n, _)| n).collect()
    }

    /// A class `struct {name} { ... }` whose one member is `levels` anonymous structs
    /// nested in one another (each a member `m`), the innermost holding `inner`.
    fn nested_anonymous(name: &str, levels: usize, inner: &str) -> String {
        let mut s = inner.to_string();
        for _ in 0..levels {
            s = format!("struct {{ {s} }} m;");
        }
        format!("struct {name} {{ {s} }};\n")
    }

    /// Needs g++ (clang++ too when installed). An anonymous class used by many members
    /// (`decltype(a) f0, f1, f2;`), nested, has its shape worked out once per lookup and
    /// anonymous depth, not once per path to it (#769): 3 members a level, 16 levels deep,
    /// took exponential time. 16 anonymous classes deep is still one class in two units,
    /// 17 deep still never merged.
    #[test]
    fn reused_anonymous_classes_are_shaped_once() {
        let fan = |levels: usize| {
            let mut s = "struct { int z; } a0;".to_string();
            for i in 1..levels {
                let body: String = (0..3)
                    .map(|k| format!("decltype(a{}) f{k}; ", i - 1))
                    .collect();
                s = format!("{s} struct {{ {body}}} a{i};");
            }
            format!("struct S {{ {s} }};\n")
        };
        let mut runs = vec![("g++", "-gdwarf-5", "g++", "-gdwarf-4 -fdebug-types-section")];
        if std::process::Command::new("clang++")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            runs.push((
                "g++",
                "-gdwarf-5",
                "clang++",
                "-gdwarf-5 -fdebug-types-section",
            ));
        }
        for (i, run) in runs.into_iter().enumerate() {
            // Anonymous classes nested: 8, 16 (the most compared), 17.
            for (levels, merged) in [(8, true), (16, true), (17, false)] {
                let ctx = format!("{run:?} {levels}");
                let dir = crate::review::test_support::scratch(&format!("769-fan-{i}-{levels}"));
                let d = fan(levels);
                fs::write(
                    dir.join("u1.cpp"),
                    format!("{d}S *s1;\nint other();\nint main() {{ return other() + (int)sizeof(S); }}\n"),
                )
                .unwrap();
                fs::write(
                    dir.join("u2.cpp"),
                    format!("{d}S *s2;\nint other() {{ return (int)sizeof(S); }}\n"),
                )
                .unwrap();
                for (cc, flags, file) in [(run.0, run.1, "u1"), (run.2, run.3, "u2")] {
                    let mut args = vec!["-std=c++17", "-O0", "-g", "-c"];
                    args.extend(flags.split(' '));
                    let src = format!("{file}.cpp");
                    let obj = format!("{file}.o");
                    args.extend([src.as_str(), "-o", obj.as_str()]);
                    compile(&dir, cc, &args);
                }
                compile(&dir, "g++", &["u1.o", "u2.o", "-o", "m"]);
                std::thread::sleep(std::time::Duration::from_millis(50));
                let path = dir.join("m");
                let path = path.to_str().unwrap();
                ANONYMOUS_SHAPES.with(|n| n.set(0));
                let got = type_layout(path, "S", 0).map(|(_, n, m)| (n, m.len()));
                let shaped = ANONYMOUS_SHAPES.with(|n| n.get());
                // Each anonymous class once per unit and depth it is reached at: at most
                // levels * (levels + 1) / 2 a unit (some slack), where each path took 3^levels.
                assert!(
                    shaped <= 4 * levels * (levels + 1),
                    "{ctx}: {shaped} shaped"
                );
                match merged {
                    true => {
                        let size = (0..levels as u32).map(|k| 4 * 3u64.pow(k)).sum::<u64>();
                        let (n, members) = got.unwrap_or_else(|e| panic!("{ctx}: {e}"));
                        assert_eq!(n, Some(size), "{ctx}");
                        assert_eq!(members, levels, "{ctx}");
                    }
                    false => {
                        let e = got.expect_err(&ctx).to_string();
                        assert!(e.contains("cannot be selected by name"), "{ctx}: {e}");
                    }
                }
            }
        }
    }

    /// Needs g++. Pointer chains 63 stars long to anonymous classes nested 16 and 17 deep
    /// are keyed on a 2 MB stack (#784): each hop took a call, so 16 levels of 63 hops
    /// overflowed it. 16 deep is one class in two units, 17 deep is refused. Runs in a
    /// child process, so an overflow fails this test rather than aborting the others.
    #[test]
    fn pointer_chains_to_nested_anonymous_classes_fit_a_small_stack() {
        const NAME: &str = "pointer_chains_to_nested_anonymous_classes_fit_a_small_stack";
        if std::env::var_os("PETARD_TEST_784_CHILD").is_none() {
            let module = module_path!().split_once("::").map_or("", |(_, m)| m);
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([&format!("{module}::{NAME}"), "--exact", "--nocapture"])
                .env("PETARD_TEST_784_CHILD", "1")
                .output()
                .unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{:?}: {said}", out.status);
            assert!(said.contains("1 passed"), "{said}");
            return;
        }
        let stars = "*".repeat(63);
        for (levels, merged) in [(16, true), (17, false)] {
            let mut body = "int l0; int z;".to_string();
            for i in 0..levels {
                body = format!("int l{}; struct {{ {body} }} {stars}m{i};", i + 1);
            }
            let d = format!("struct S {{ {body} }};\n");
            let dir = crate::review::test_support::scratch(&format!("784-chains-{levels}"));
            fs::write(
                dir.join("u1.cpp"),
                format!(
                    "{d}S *s1;\nint other();\nint main() {{ return other() + (int)sizeof(S); }}\n"
                ),
            )
            .unwrap();
            fs::write(
                dir.join("u2.cpp"),
                format!("{d}S *s2;\nint other() {{ return (int)sizeof(S); }}\n"),
            )
            .unwrap();
            for (flags, file) in [
                ("-gdwarf-5", "u1"),
                ("-gdwarf-4 -fdebug-types-section", "u2"),
            ] {
                let mut args = vec!["-std=c++17", "-O0", "-g", "-c"];
                args.extend(flags.split(' '));
                let src = format!("{file}.cpp");
                let obj = format!("{file}.o");
                args.extend([src.as_str(), "-o", obj.as_str()]);
                compile(&dir, "g++", &args);
            }
            compile(&dir, "g++", &["u1.o", "u2.o", "-o", "m"]);
            let path = dir.join("m").to_str().unwrap().to_string();
            let got = std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || {
                    type_layout(&path, "S", 0)
                        .map(|(_, n, m)| (n, m.len()))
                        .map_err(|e| e.to_string())
                })
                .unwrap()
                .join()
                .unwrap();
            match merged {
                true => assert_eq!(got, Ok((Some(16), 2)), "{levels} levels"),
                false => {
                    let e = got.expect_err("17 levels");
                    assert!(e.contains("cannot be selected by name"), "{e}");
                }
            }
        }
    }

    /// Definitions of one shape are one class only when no two of their template value
    /// parameters disagree (#769): one that lists none bridges a `true` and a `false`,
    /// but merges with neither, in whatever order they are found.
    #[test]
    fn alike_definitions_are_grouped_whatever_their_order() {
        let shape: ClassShape = Some((Some(4), vec![]));
        let other: ClassShape = Some((Some(8), vec![]));
        let b = |v: i128| {
            Some(Literal {
                ty: Some("bool".into()),
                value: v,
                bits: Some((8, false)),
            })
        };
        let bare: ClassIdentity = (shape.clone(), Some(vec![None]));
        let yes: ClassIdentity = (shape.clone(), Some(vec![b(1)]));
        let no: ClassIdentity = (shape.clone(), Some(vec![b(0)]));
        let yes2: ClassIdentity = (shape.clone(), Some(vec![b(1)]));
        let wide: ClassIdentity = (other, Some(vec![None]));
        let all = [&bare, &yes, &no, &yes2, &wide];
        // Every order of the five: the same entries, by identity.
        let mut orders: Vec<Vec<usize>> = vec![vec![]];
        for _ in 0..all.len() {
            orders = orders
                .into_iter()
                .flat_map(|o| {
                    (0..all.len())
                        .filter(|i| !o.contains(i))
                        .map(|i| {
                            let mut o = o.clone();
                            o.push(i);
                            o
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
        }
        assert_eq!(orders.len(), 120);
        for order in orders {
            let ids: Vec<&ClassIdentity> = order.iter().map(|&i| all[i]).collect();
            let kinds = distinct_kinds(&ids);
            let mut got: Vec<&ClassIdentity> = kinds.iter().map(|&k| ids[k]).collect();
            got.sort_by_key(|id| format!("{id:?}"));
            let mut want = vec![&bare, &yes, &no, &wide];
            want.sort_by_key(|id| format!("{id:?}"));
            assert_eq!(got, want, "{order:?}");
        }
        // Without the `false`, the bare one and both `true`s are one class.
        let kinds = distinct_kinds(&[&yes, &bare, &yes2]);
        assert_eq!(kinds, vec![0]);
        let kinds = distinct_kinds(&[&bare, &wide, &yes]);
        assert_eq!(kinds, vec![0, 1]);
    }

    /// Needs g++ (clang++ too when installed). Type units (`-fdebug-types-section`)
    /// mixed with ordinary units name a class as the units do (#757): gcc's DWARF 4 type
    /// units define an enumeration outside its namespace, pointing at its declaration;
    /// clang's nest a class's members in a nameless stub of the class around them. A
    /// class whose members have such types is one class, a nested class lists by its
    /// scoped name, and each name a refusal lists asks for its entry. Two anonymous
    /// member classes of one size but other members are not one type; anonymous classes
    /// are compared 16 deep alike however the units nest them, and deeper never merged.
    #[test]
    fn type_units_mixed_with_units_name_classes_alike() {
        let shared = format!(
            "{}{}{}",
            r#"#include <functional>
#include <map>
#include <vector>
template <class T> struct Box { T t; struct In { T i; int j; }; In in; };
struct Outer { struct Node { char c[7]; }; Node n; };
struct Node { int v; Node *next; };
"#,
            nested_anonymous("Deep9", 9, "int v;"),
            nested_anonymous("Deep16", 16, "int v;"),
        );
        let a = format!(
            "{shared}{}{}",
            nested_anonymous("Deep17", 17, "int v;"),
            r#"struct Anon { struct { int a; int b; } m; };
std::map<int, int> m1; std::function<int()> f1; std::vector<int> v1; Box<int> b1;
Outer o1; Node n1; Anon an1; Deep9 d9a; Deep16 d16a; Deep17 d17a;
int other();
int main() { return b1.t + o1.n.c[0] + n1.v + an1.m.a + (int)m1.size() + other(); }
"#
        );
        let b = format!(
            "{shared}{}{}",
            nested_anonymous("Deep17", 17, "float v;"),
            r#"struct Anon { struct { long a; } m; };
std::map<int, int> m2; std::function<int()> f2; std::vector<int> v2; Box<int> b2;
Outer o2; Node n2; Anon an2; Deep9 d9b; Deep16 d16b; Deep17 d17b;
int other() { return b2.t + o2.n.c[0] + n2.v + (int)an2.m.a + (int)m2.size(); }
"#
        );
        let have = |cc: &str| {
            std::process::Command::new(cc)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let types4 = "-gdwarf-4 -fdebug-types-section";
        let types5 = "-gdwarf-5 -fdebug-types-section";
        let mut runs = vec![
            ("g++", types4, "g++", "-gdwarf-5"),
            ("g++", "-gdwarf-5", "g++", types4),
        ];
        if have("clang++") {
            runs.extend([
                ("clang++", types4, "clang++", "-gdwarf-5"),
                ("clang++", "-gdwarf-4", "clang++", types5),
                ("clang++", types5, "g++", types4),
            ]);
        }
        for (i, run) in runs.into_iter().enumerate() {
            let dir = crate::review::test_support::scratch(&format!("757-tu-{i}"));
            fs::write(dir.join("u1.cpp"), &a).unwrap();
            fs::write(dir.join("u2.cpp"), &b).unwrap();
            for (cc, flags, file) in [(run.0, run.1, "u1"), (run.2, run.3, "u2")] {
                let mut args = vec!["-std=c++17", "-O0", "-g", "-c"];
                args.extend(flags.split(' '));
                let src = format!("{file}.cpp");
                let obj = format!("{file}.o");
                args.extend([src.as_str(), "-o", obj.as_str()]);
                compile(&dir, cc, &args);
            }
            compile(&dir, "g++", &["u1.o", "u2.o", "-o", "m"]);
            // Old enough that its identity is known, so the name index is built.
            std::thread::sleep(std::time::Duration::from_millis(50));
            let path = dir.join("m");
            let path = path.to_str().unwrap();
            let ctx = format!("{run:?}");
            for (asked, size) in [
                ("std::_Rb_tree_node_base", 32),
                ("std::_Function_base", 24),
                ("Box<int>", 12),
                ("Box<int>::In", 8),
                ("std::_Vector_base<int, std::allocator<int> >", 24),
                ("Outer::Node", 7),
                ("::Node", 16),
                ("Deep9", 4),
                ("Deep16", 4),
            ] {
                let (_, got, _) =
                    type_layout(path, asked, 0).unwrap_or_else(|e| panic!("{ctx}: {asked}: {e}"));
                assert_eq!(got, Some(size), "{ctx}: {asked}");
            }
            let names = listing_round_trips(path, "Node", &ctx);
            assert_eq!(names.len(), 2, "{ctx}: {names:?}");
            assert!(names.iter().any(|n| n == "Outer::Node"), "{ctx}: {names:?}");
            assert!(names.iter().any(|n| n == "::Node"), "{ctx}: {names:?}");
            for asked in ["Anon", "Deep17"] {
                let e = type_layout(path, asked, 0)
                    .map(|(_, n, _)| n)
                    .expect_err(asked)
                    .to_string();
                assert!(e.contains("cannot be selected by name"), "{ctx}: {e}");
            }
        }
    }

    /// Each DIE [`for_each_named_type`] visits for `head`: name, scoped name, unit, offset.
    fn named_type_visits(dwarf: &gimli::Dwarf<Reader<'_>>, head: &str) -> Vec<String> {
        let mut out = Vec::new();
        for_each_named_type(dwarf, head, &mut |name, full, unit, at| {
            let unit_at = unit.header.offset();
            out.push(format!("{name} {full:?} {unit_at:?} {:#x}", at.0));
            true
        })
        .unwrap();
        out
    }

    /// Needs g++ (clang++ too when installed). #808: a lookup reads the same whether or
    /// not the file has settled. With its identity unknown (a file just written) the
    /// lookup used to walk the units, which took clang's type unit stubs in the ordinary
    /// units for types of their own, so `S` named 3 types instead of 1. The walk and the
    /// name index now visit the same DIEs, and an unsettled file gets an index of its
    /// own; `type_layout`'s answers agree, asked again and again either way.
    #[test]
    fn named_types_read_alike_whether_or_not_the_file_has_settled() {
        let chain = (0..70).fold("int K::*".to_string(), |t, _| format!("{t} K::*"));
        let shared = format!(
            "typedef struct {{ int k; }} K;\nstruct S {{ {chain} p; }};\n\
             struct Outer {{ struct Node {{ char c[7]; }}; Node n; }};\n\
             struct Node {{ int v; Node *next; }};\n\
             namespace ns {{ struct A {{ struct In {{ short s[3]; }}; In in; long l; }}; }}\n"
        );
        let u1 = format!(
            "{shared}S s1; Outer o1; Node n1; ns::A a1; int other();\n\
             int main() {{ return o1.n.c[0] + n1.v + a1.in.s[0] + other(); }}\n"
        );
        let u2 = format!(
            "{shared}S s2; Outer o2; Node n2; ns::A a2;\n\
             int other() {{ return o2.n.c[0] + n2.v + a2.in.s[1]; }}\n"
        );
        let types4: &[&str] = &["-gdwarf-4", "-fdebug-types-section"];
        let types5: &[&str] = &["-gdwarf-5", "-fdebug-types-section"];
        for (cc, flags) in cxx_runs(&[types4, types5, &["-gdwarf-5"]]) {
            let ctx = format!("{cc} {flags:?}");
            let dir = crate::review::test_support::scratch("808-settle");
            fs::write(dir.join("u1.cpp"), &u1).unwrap();
            fs::write(dir.join("u2.cpp"), &u2).unwrap();
            for unit in ["u1", "u2"] {
                let (src, obj) = (format!("{unit}.cpp"), format!("{unit}.o"));
                let mut args = vec!["-O0", "-g", "-c"];
                args.extend(flags.iter().copied());
                args.extend([src.as_str(), "-o", obj.as_str()]);
                compile(&dir, cc, &args);
            }
            compile(&dir, "g++", &["u1.o", "u2.o", "-o", "m"]);
            let path = dir.join("m").display().to_string();
            let data = fs::read(&path).unwrap();
            let file = object::File::parse(&*data).unwrap();
            let sections = open_dwarf(&path, &file).unwrap();
            let dwarf = borrow_dwarf(&sections, file.is_little_endian());
            let id = DwarfFileId::new(&path, &fs::metadata(&path).unwrap(), None);

            // g++'s DWARF 4 type units define `ns::A` outside `ns`; its nested `In` is
            // `ns::A::In` to the walk as to the index (#913).
            for head in ["S", "K", "Outer", "Node", "A", "In"] {
                let walked = named_type_visits(&dwarf, head);
                let indexed = {
                    let _open = OpenDwarf::enter(&dwarf, Some(&id), None);
                    named_type_visits(&dwarf, head)
                };
                assert_eq!(walked, indexed, "{ctx}: {head}");
            }
            let answers = |known: bool| -> Vec<String> {
                [
                    "S",
                    "::S",
                    "Outer::Node",
                    "::Node",
                    "Node",
                    "K",
                    "ns::A::In",
                    "A::In",
                ]
                .iter()
                .map(|asked| {
                    let _open = OpenDwarf::enter(&dwarf, known.then_some(&id), None);
                    match find_type_layout(&dwarf, asked, 0, None) {
                        Ok(Some(Ok((name, size, members)))) => {
                            format!("{asked}: {name} {size:?} {}", members.len())
                        }
                        Ok(Some(Err(e))) => format!("{asked}: {e}"),
                        Ok(None) => format!("{asked}: none"),
                        Err(e) => format!("{asked}: {e:#}"),
                    }
                })
                .collect()
            };
            let settled = answers(true);
            if flags.contains(&"-fdebug-types-section") {
                assert!(
                    settled[0].starts_with("S: S Some(8) 1"),
                    "{ctx}: {settled:?}"
                );
            }
            assert!(
                settled[6].starts_with("ns::A::In: In Some(6) 1"),
                "{ctx}: {settled:?}"
            );
            for known in [false, true, false, false] {
                assert_eq!(answers(known), settled, "{ctx}: identity known: {known}");
            }
        }
    }

    /// Needs g++ (clang++ too when installed). A scoped request reads only the DIEs of its
    /// scoped name (#913): `big::S150::In` among 200 classes named `In`, each in its own
    /// type unit with clang's `-fdebug-types-section`, reads that one, not all 200.
    #[test]
    fn a_scoped_request_reads_only_its_scoped_name() {
        let n = 200;
        let mut src = String::from("namespace big {\n");
        for i in 0..n {
            src.push_str(&format!(
                "struct S{i} {{ int a; struct In {{ char c[{}]; }} in; }};\n",
                i % 7 + 1
            ));
        }
        src.push_str("}\n");
        for i in 0..n {
            src.push_str(&format!("big::S{i} g{i};\n"));
        }
        src.push_str("int main() { return g0.a; }\n");
        let types4: &[&str] = &["-gdwarf-4", "-fdebug-types-section"];
        for (cc, flags) in cxx_runs(&[types4, &["-gdwarf-5"]]) {
            let ctx = format!("{cc} {flags:?}");
            let dir = crate::review::test_support::scratch("913-scoped");
            fs::write(dir.join("big.cpp"), &src).unwrap();
            let mut args = vec!["-O0", "-g"];
            args.extend(flags.iter().copied());
            args.extend(["big.cpp", "-o", "big"]);
            compile(&dir, cc, &args);
            let path = dir.join("big").display().to_string();
            wait_settled(Path::new(&path));
            for (asked, size) in [("big::S150::In", 150 % 7 + 1), ("big::S7::In", 1)] {
                let reads = || NAMED_TYPE_READS.with(std::cell::Cell::get);
                let before = reads();
                let (name, got, _) = type_layout(&path, asked, 0).unwrap();
                assert_eq!((name.as_str(), got), ("In", Some(size)), "{ctx}: {asked}");
                // Once to gather the definitions, once to lay the chosen one out; g++'s
                // type units add a stub of the same name. Not one per `In`.
                let read = reads() - before;
                assert!((2..=4).contains(&read), "{ctx}: {asked}: {read} DIEs read");
            }
            // An unscoped name still reads every `In`, and is refused as ambiguous.
            let err = type_layout(&path, "In", 0).unwrap_err().to_string();
            assert!(err.contains("different types"), "{ctx}: {err}");
            assert!(type_layout(&path, "big::S9999::In", 0).is_err(), "{ctx}");
        }
    }

    /// Needs g++ (clang++ too when installed). Every name a refusal lists asks for its
    /// entry (#757): beside a namespace's class of the same name, a class at global scope
    /// is listed with its `::` even when the namespace's is not among those listed.
    #[test]
    fn refusal_listings_ask_for_their_entries() {
        let src = r#"template <auto V> struct A { char pad[sizeof(V) * 10]; int x; };
namespace n { template <auto V> struct A { long q[3]; }; }
A<(short)97> a_sh; A<97> a_int; A<(signed char)97> a_sc; n::A<97> n_int;
int main() { return a_sh.x + a_int.x + a_sc.x + (int)n_int.q[0]; }
"#;
        for (cc, flags) in cxx_runs(&[&["-gdwarf-4"], &["-gdwarf-5"]]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("757-rt-{tag}"));
            fs::write(dir.join("a.cpp"), src).unwrap();
            let mut args = vec!["-std=c++17", "-O0", "-g"];
            args.extend(flags);
            args.extend(["a.cpp", "-o", "c"]);
            compile(&dir, cc, &args);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let path = dir.join("c");
            let path = path.to_str().unwrap();
            for asked in ["::A<97>", "A<97>"] {
                let refused = type_layout(path, asked, 0).is_err();
                // gcc names the three global classes alike.
                if cc == "g++" {
                    assert!(refused, "{tag}: {asked}");
                }
                if refused {
                    let names = listing_round_trips(path, asked, &tag);
                    if asked == "::A<97>" {
                        assert!(
                            names.iter().all(|n| n.starts_with("::A<")),
                            "{tag}: {names:?}"
                        );
                    }
                }
            }
        }
    }

    /// Needs g++ (clang++ too when installed). gcc names the `int`, `short`, `signed
    /// char` and `wchar_t` 97 of a `template <auto V>` all `A<97>` (#757): an untyped
    /// `A<97>` is refused there, listing them as they can be asked for, and each typed
    /// spelling finds its own class with its own size, in `type_layout` and in the class
    /// lookups behind virtual base placement. The same class defined in two units is
    /// one; two classes of one unscoped name are refused, each found by its scoped name.
    #[test]
    fn template_value_parameters_tell_alike_names_apart() {
        let a = r#"template <auto V> struct A { char pad[sizeof(V) * 100]; int x; };
template <> struct A<97> { int x; };
A<97> a_int; A<(signed char)97> a_sc; A<(short)97> a_sh; A<'a'> a_ch; A<L'a'> a_w;
template <auto V> struct B { int y; };
B<1> b_int; B<1u> b_u;
struct S { int s; long t; }; S s_a;
namespace n1 { struct Node { int a; }; } n1::Node node1;
int other();
int main() { return a_int.x + a_sc.x + a_sh.x + a_ch.x + a_w.x + b_int.y + b_u.y + other(); }
"#;
        let b = r#"template <auto V> struct A { char pad[sizeof(V) * 100]; int x; };
A<(short)97> b_sh;
struct S { int s; long t; }; S s_b;
namespace n2 { struct Node { long b[4]; }; } n2::Node node2;
int other() { return b_sh.x + s_b.s + (int)node2.b[0]; }
"#;
        for (cc, flags) in cxx_runs(&[
            &["-gdwarf-4"],
            &["-gdwarf-5"],
            &["-gdwarf-4", "-fdebug-types-section"],
        ]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("757-alike-{tag}"));
            fs::write(dir.join("a.cpp"), a).unwrap();
            fs::write(dir.join("b.cpp"), b).unwrap();
            let mut args = vec!["-std=c++17", "-O0", "-g"];
            args.extend(flags);
            args.extend(["a.cpp", "b.cpp", "-o", "c"]);
            compile(&dir, cc, &args);
            let path = dir.join("c");
            let path = path.to_str().unwrap();
            for (asked, size) in [
                ("A<(int)97>", 4),
                ("A<(signed char)97>", 104),
                ("A<(short)97>", 204),
                ("A< (short int) 0x61 >", 204),
                ("A<'a'>", 104),
                ("A<(char)97>", 104),
                ("A<L'a'>", 404),
                ("A<(wchar_t)97>", 404),
                ("B<1u>", 4),
                ("B<(int)1>", 4),
                ("S", 16),
                ("n1::Node", 4),
                ("::n2::Node", 32),
            ] {
                let (_, got, members) =
                    type_layout(path, asked, 0).unwrap_or_else(|e| panic!("{tag}: {asked}: {e}"));
                assert_eq!(got, Some(size), "{tag}: {asked}");
                assert!(!members.is_empty(), "{tag}: {asked}");
            }
            let refused = |asked: &str, listed: &[&str]| {
                let e = type_layout(path, asked, 0).map(|(r, n, _)| (r, n));
                let e = e.expect_err(&format!("{tag}: {asked}")).to_string();
                assert!(e.contains("different types"), "{tag}: {asked}: {e}");
                assert!(!e.contains("unreadable"), "{tag}: {asked}: {e}");
                for l in listed {
                    assert!(e.contains(l), "{tag}: {asked}: {l} in {e}");
                }
                e
            };
            refused("Node", &["n1::Node (4 bytes)", "n2::Node (32 bytes)"]);
            if cc == "g++" {
                let e = refused(
                    "A<97>",
                    &[
                        "A<(int)97> (4 bytes)",
                        "A<(signed char)97> (104 bytes)",
                        "A<(short)97> (204 bytes)",
                        "A<(wchar_t)97> (404 bytes)",
                    ],
                );
                // gcc names the `char` one `A<'a'>`: not this name.
                assert!(!e.contains("A<(char)97>"), "{tag}: {e}");
                refused(
                    "B<1>",
                    &["B<(int)1> (4 bytes)", "B<(unsigned int)1> (4 bytes)"],
                );
            } else {
                // clang names each apart: `A<97>` is the int one.
                for (asked, size) in [("A<97>", 4), ("B<1>", 4), ("A<(short)97>", 204)] {
                    let (resolved, got, _) = type_layout(path, asked, 0).unwrap();
                    assert_eq!(got, Some(size), "{tag}: {asked} as {resolved}");
                }
            }
            // The lookups behind virtual base placement take the typed RTTI spelling.
            with_dwarf(path, |dwarf| {
                for (rtti, size) in [
                    ("A<97>", Some(4)),
                    ("A<(short)97>", Some(204)),
                    ("A<(signed char)97>", Some(104)),
                    ("A<(char)97>", Some(104)),
                    ("A<(wchar_t)97>", Some(404)),
                    ("B<1u>", Some(4)),
                    ("A<(long)97>", None),
                ] {
                    let key = rtti_class_key(rtti);
                    assert_eq!(class_size_named(dwarf, &key), size, "{tag}: {rtti}");
                    let extents = class_extents_named(dwarf, &key);
                    assert_eq!(extents.is_some(), size.is_some(), "{tag}: {rtti}");
                }
                Ok(Some(()))
            })
            .unwrap();
        }
    }

    /// Needs g++. C++ base classes are listed as subobjects named by their class, at the
    /// offsets the program itself computes (`static_cast` pointer differences): single,
    /// multiple, empty (EBO) and nested inheritance, with each base's own members and its
    /// vptr when expanded. A virtual base has no offset (#698).
    #[test]
    fn cpp_base_classes_are_listed_at_their_offsets() {
        let src = r#"#include <cstdio>
struct Base { long b0; int b1; virtual ~Base() {} };
struct Derived : Base { int d; char e; };
class A { public: int a; };
struct B { double b; };
struct Multi : A, B { char m; };
struct Empty {};
struct Ebo : Empty { int x; };
struct Ebo2 : Empty, A { int y; };
struct Nested : Derived { short n; };
struct V { int v; };
struct L : virtual V { int l; };
struct R : virtual V { int r; };
struct Diamond : L, R { int z; };
struct AnonA : A { union { int A; long w; }; };
AnonA g_anon_a;
namespace n1 { typedef struct { int q; } T; }
namespace n2 { typedef struct { int q; } T; }
struct AnonTd : n1::T, n2::T { int at; };
typedef struct { int g; } G;
struct OneAnon : G { int o; };
AnonTd g_anon_td; OneAnon g_one_anon;
n1::T g_t1; n2::T g_t2; G g_g;
namespace n3 { typedef struct { int q; } U; }
namespace n4 { typedef struct { int q; } U; }
struct Untyped : n3::U, n4::U { int u; } g_untyped;
namespace { typedef struct { int q; } AnT; }
struct InAnon : AnT { int ia; } g_in_anon;
template <typename X, int N> struct Box { X x; int n[N]; };
struct FromBox : Box<long, 2>, Box<Box<char, 1>, 1> { int f; } g_from_box;
#define AT(o, T, path, p) printf(#T " " path " %td\n", (char *)(p) - (char *)&o)
int main() {
  Derived dd; Multi mu; Ebo eb; Ebo2 e2; Nested ne; Diamond di;
  AT(dd, Derived, "Base", static_cast<Base *>(&dd));
  AT(dd, Derived, "Base._vptr.Base", static_cast<Base *>(&dd));
  AT(dd, Derived, "Base.b0", &dd.b0);
  AT(dd, Derived, "Base.b1", &dd.b1);
  AT(dd, Derived, "d", &dd.d);
  AT(dd, Derived, "e", &dd.e);
  AT(mu, Multi, "A", static_cast<A *>(&mu));
  AT(mu, Multi, "A.a", &mu.a);
  AT(mu, Multi, "B", static_cast<B *>(&mu));
  AT(mu, Multi, "B.b", &mu.b);
  AT(mu, Multi, "m", &mu.m);
  AT(eb, Ebo, "Empty", static_cast<Empty *>(&eb));
  AT(eb, Ebo, "x", &eb.x);
  AT(e2, Ebo2, "Empty", static_cast<Empty *>(&e2));
  AT(e2, Ebo2, "A", static_cast<A *>(&e2));
  AT(e2, Ebo2, "A.a", &e2.a);
  AT(e2, Ebo2, "y", &e2.y);
  AT(ne, Nested, "Derived", static_cast<Derived *>(&ne));
  AT(ne, Nested, "Derived.Base", static_cast<Base *>(&ne));
  AT(ne, Nested, "Derived.Base.b0", &ne.b0);
  AT(ne, Nested, "Derived.Base.b1", &ne.b1);
  AT(ne, Nested, "Derived.d", &ne.d);
  AT(ne, Nested, "Derived.e", &ne.e);
  AT(ne, Nested, "n", &ne.n);
  AT(di, Diamond, "L", static_cast<L *>(&di));
  AT(di, Diamond, "L.l", &di.l);
  AT(di, Diamond, "R", static_cast<R *>(&di));
  AT(di, Diamond, "R.r", &di.r);
  AT(di, Diamond, "z", &di.z);
  return 0;
}
"#;
        for (cc, flags) in cxx_runs(&[
            &["-gdwarf-4"],
            &["-gdwarf-5"],
            &["-gdwarf-4", "-fdebug-types-section"],
        ]) {
            let tag = format!("{cc}{}", flags.join(""));
            let dir = crate::review::test_support::scratch(&format!("698-bases-{tag}"));
            fs::write(dir.join("b.cpp"), src).unwrap();
            let mut args = vec!["-O0", "-g"];
            args.extend(flags);
            args.extend(["b.cpp", "-o", "b"]);
            compile(&dir, cc, &args);
            let path = dir.join("b");
            let out = std::process::Command::new(&path).output().unwrap();
            assert!(out.status.success(), "{tag}");
            let path = path.to_str().unwrap();
            let printed = String::from_utf8(out.stdout).unwrap();
            // gcc names the vptr `_vptr.C`, clang `_vptr$C`.
            let vptr = if cc == "g++" { "_vptr." } else { "_vptr$" };
            let mut checked = 0;
            for line in printed.lines() {
                let mut words = line.split(' ');
                let (ty, name, at) = (words.next().unwrap(), words.next().unwrap(), words.next());
                let name = name.replace("_vptr.", vptr);
                let name = name.as_str();
                let at: u64 = at.unwrap().parse().unwrap();
                let (_, _, members) = type_layout(path, ty, 2).unwrap();
                let m = members.iter().find(|m| m.name == name);
                let m = m.unwrap_or_else(|| panic!("{tag}: no {ty} {name} in {members:?}"));
                assert_eq!(m.offset, Some(at), "{tag}: {ty} {name}");
                let last = name.rsplit('.').next().unwrap();
                // Bases are the capitalised names; the vptr is a member.
                let base = !name.contains("_vptr") && last.starts_with(char::is_uppercase);
                assert_eq!(m.base.is_some(), base, "{tag}: {ty} {name}");
                if base {
                    assert_eq!(m.base, Some(BaseKind::Direct), "{tag}: {ty} {name}");
                    let ty_name = m.type_name.trim_start_matches("struct ");
                    assert_eq!(ty_name, last, "{tag}: {ty} {name}");
                }
                checked += 1;
            }
            assert_eq!(checked, 29, "{tag}: {printed}");
            // The vptr is the base's own (artificial) member, a pointer.
            let (_, size, members) = type_layout(path, "Derived", 1).unwrap();
            assert_eq!(size, Some(32), "{tag}");
            let own = format!("Base.{vptr}Base");
            let own = members.iter().find(|m| m.name == own).unwrap();
            assert_eq!(
                (own.offset, own.kind),
                (Some(0), Some(ScalarKind::Pointer)),
                "{tag}"
            );
            // Depth 0 lists the base as one entry covering its bytes, in DIE order.
            let (_, _, members) = type_layout(path, "Multi", 0).unwrap();
            let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, ["A", "B", "m"], "{tag}");
            let sizes: Vec<_> = members.iter().map(|m| m.size).collect();
            assert_eq!(sizes, [Some(4), Some(8), Some(1)], "{tag}");
            // Virtual bases: no offset, wherever they are listed, nor for their members.
            let (_, _, members) = type_layout(path, "L", 1).unwrap();
            let v = members.iter().find(|m| m.name == "V").unwrap();
            assert_eq!((v.offset, v.base), (None, Some(BaseKind::Virtual)), "{tag}");
            assert_eq!(v.size, Some(4), "{tag}");
            let vv = members.iter().find(|m| m.name == "V.v").unwrap();
            assert_eq!(vv.offset, None, "{tag}");
            let own = format!("{vptr}L");
            assert!(members.iter().any(|m| m.name == own), "{tag}: {members:?}");
            let (_, _, members) = type_layout(path, "Diamond", 1).unwrap();
            let v = members.iter().find(|m| m.name == "L.V").unwrap();
            assert_eq!((v.offset, v.base), (None, Some(BaseKind::Virtual)), "{tag}");
            // A base named like a field of an anonymous union takes its scoped name.
            let (_, _, members) = type_layout(path, "AnonA", 0).unwrap();
            let placed: Vec<_> = members
                .iter()
                .map(|m| (m.name.as_str(), m.offset))
                .collect();
            assert_eq!(
                placed,
                [("::A", Some(0)), ("A", Some(8)), ("w", Some(8))],
                "{tag}"
            );
            // Classes named only by a typedef take its name, scoped when two collide
            // (#709).
            let (_, _, members) = type_layout(path, "AnonTd", 1).unwrap();
            let placed: Vec<_> = members
                .iter()
                .map(|m| (m.name.as_str(), m.offset))
                .collect();
            assert_eq!(
                placed,
                [
                    ("n1::T", Some(0)),
                    ("n1::T.q", Some(0)),
                    ("n2::T", Some(4)),
                    ("n2::T.q", Some(4)),
                    ("at", Some(8))
                ],
                "{tag}: {members:?}"
            );
            let (_, _, members) = type_layout(path, "OneAnon", 1).unwrap();
            let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, ["G", "G.g", "o"], "{tag}: {members:?}");
            // Typedefs nothing else uses: gcc still names the classes (by their linkage
            // name), clang writes no typedef, and its bases keep `<anon>` in their scopes.
            let (_, _, members) = type_layout(path, "Untyped", 1).unwrap();
            let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
            let want = if cc == "g++" {
                ["n3::U", "n3::U.q", "n4::U", "n4::U.q", "u"]
            } else {
                [
                    "n3::<anon>",
                    "n3::<anon>.q",
                    "n4::<anon>",
                    "n4::<anon>.q",
                    "u",
                ]
            };
            assert!(
                names == want || names == ["n3::U", "n3::U.q", "n4::U", "n4::U.q", "u"],
                "{tag}: {members:?}"
            );
            // In an anonymous namespace too, where gcc's linkage name is `<anon>` and it
            // writes no typedef: the class keeps its scope even unqualified (#718). clang
            // writes the typedef there, which names it.
            let (_, _, members) = type_layout(path, "InAnon", 1).unwrap();
            let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
            let want = if cc == "g++" {
                [
                    "(anonymous namespace)::<anon>",
                    "(anonymous namespace)::<anon>.q",
                    "ia",
                ]
            } else {
                ["AnT", "AnT.q", "ia"]
            };
            assert_eq!(names, want, "{tag}: {members:?}");
            // Template arguments spelled otherwise than the DWARF does (#718): builtin
            // type names, spaces, `> >`.
            for (asked, want) in [
                ("Box<long, 2>", 16),
                ("Box<long int,2>", 16),
                ("Box< signed long int , 2 >", 16),
                ("Box<Box<char,1>,1>", 12),
                ("Box<Box<char, 1> , 1 >", 12),
            ] {
                let (resolved, size, _) =
                    type_layout(path, asked, 0).unwrap_or_else(|e| panic!("{tag}: {asked}: {e}"));
                assert_eq!(size, Some(want), "{tag}: {asked} as {resolved}");
                assert!(resolved.starts_with("Box<"), "{tag}: {asked} as {resolved}");
            }
            assert!(type_layout(path, "Box<long long, 2>", 0).is_err(), "{tag}");
            assert!(type_layout(path, "Box<long, 3>", 0).is_err(), "{tag}");
            let (_, _, members) = type_layout(path, "FromBox", 0).unwrap();
            let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names.len(), 3, "{tag}: {members:?}");
            assert!(
                same_type_spelling(names[0], "Box<long, 2>"),
                "{tag}: {names:?}"
            );
            assert!(
                same_type_spelling(names[1], "Box<Box<char,1>,1>"),
                "{tag}: {names:?}"
            );
            // With a live object, a virtual base is placed from the subobject whose class
            // names it, reading the slot the DWARF expression gives (the ABI's -24 here).
            // The vtable must describe a Diamond (or a class derived from one) that holds
            // the whole base: the last 4 bytes of the Diamond here.
            let (_, size, _) = type_layout(path, "Diamond", 0).unwrap();
            let end = size.unwrap() - 4;
            // `V` is the virtual base (not dynamic, so no vptr to check).
            let facts = |obj: u64, vbase: u64, subobjects: &[(&str, u64)]| VtableFacts {
                vbase_offset: vbase as i64 - obj as i64,
                offset_to_top: -(obj as i64),
                subobjects: subobjects
                    .iter()
                    .map(|(c, at)| Subobject {
                        class: c.to_string(),
                        at: *at,
                        virtual_base: *c == "V",
                        address_point: false,
                    })
                    .collect::<Vec<_>>()
                    .into(),
                construction: None,
            };
            let diamond = [("Diamond", 0), ("L", 0), ("R", 16), ("V", end)];
            let slots = std::cell::RefCell::new(Vec::new());
            let read = |obj: u64, slot: u64, size: u8| {
                slots.borrow_mut().push((obj, slot, size));
                Some(facts(obj, end, &diamond))
            };
            let (_, _, members) = type_layout_live(path, "Diamond", 2, Some(&read)).unwrap();
            let at = |name: &str| members.iter().find(|m| m.name == name).unwrap().offset;
            assert_eq!(
                [at("L.V"), at("L.V.v"), at("R.V"), at("R.V.v")],
                [Some(end), Some(end), Some(end), Some(end)],
                "{tag}: {members:?}"
            );
            assert_eq!(*slots.borrow(), [(0, 24, 8), (16, 24, 8)], "{tag}");
            // Refused: a reader that cannot tell, a vtable of an unrelated class, a base
            // past the end of the object, one before its start, or one on the `L.l`
            // member (bytes 8..12) or on R's vptr (bytes 16..24) of the Diamond's
            // non-virtual layout (#718).
            let refused: [&VbaseReader<'_>; 6] = [
                &|_, _, _| None,
                &|obj, _, _| Some(facts(obj, end, &[("Multi", 0), ("A", 0), ("B", 4)])),
                &|obj, _, _| Some(facts(obj, end + 1, &diamond)),
                &|obj, _, _| {
                    let mut f = facts(obj, end, &diamond);
                    f.vbase_offset = -(obj as i64) - 4;
                    Some(f)
                },
                &|obj, _, _| {
                    Some(facts(
                        obj,
                        8,
                        &[("Diamond", 0), ("L", 0), ("R", 16), ("V", 8)],
                    ))
                },
                &|obj, _, _| {
                    Some(facts(
                        obj,
                        18,
                        &[("Diamond", 0), ("L", 0), ("R", 16), ("V", 18)],
                    ))
                },
            ];
            for (i, read) in refused.into_iter().enumerate() {
                let (_, _, members) = type_layout_live(path, "Diamond", 1, Some(read)).unwrap();
                let v = members.iter().find(|m| m.name == "L.V").unwrap();
                assert_eq!(v.offset, None, "{tag}: reader {i}");
            }
            // The vptr must be the address point of the subobject whose class names the
            // base (#718): a vtable saying the object starts at the `R` (offset-to-top 0)
            // describes a subobject there that is no `R` of the Diamond, and one whose
            // RTTI class has an `L` only elsewhere does not place `L.V`.
            let shared = |obj: u64, _: u64, _: u8| {
                let mut f = facts(obj, end, &diamond);
                f.offset_to_top = 0;
                f.vbase_offset = end as i64 - obj as i64;
                Some(f)
            };
            let (_, _, members) = type_layout_live(path, "Diamond", 1, Some(&shared)).unwrap();
            let at = |name: &str| members.iter().find(|m| m.name == name).unwrap().offset;
            assert_eq!([at("L.V"), at("R.V")], [Some(end), None], "{tag}");
            let elsewhere = |obj: u64, _: u64, _: u8| {
                Some(facts(
                    obj,
                    end,
                    &[("X", 0), ("A", 0), ("L", 16), ("V", end)],
                ))
            };
            let (_, _, members) = type_layout_live(path, "L", 1, Some(&elsewhere)).unwrap();
            let v = members.iter().find(|m| m.name == "V").unwrap();
            assert_eq!(v.offset, None, "{tag}");
        }
    }

    /// Needs g++ (clang++ too when installed). A C++ `class` has a layout, by name and as a
    /// member expanded one level, at DWARF 4 and 5; its static data member (a declared
    /// `DW_TAG_member` at gcc's DWARF 4 and clang 14's 4 and 5) and member function take
    /// no place in it (#673, #698).
    #[test]
    fn cpp_classes_have_a_layout() {
        let src = "class Pt { public: int x; static int count; long y; \
                   int sum() const { return x + (int)y; } };\n\
                   int Pt::count;\n\
                   struct Holder { char tag; Pt p; } g_h;\n\
                   int main() { return g_h.p.sum(); }\n";
        for (cc, flags) in cxx_runs(&[&["-gdwarf-4"], &["-gdwarf-5"]]) {
            let version = format!("{cc} {}", flags[0]);
            let dir = crate::review::test_support::scratch(&format!("673-class-{cc}{}", flags[0]));
            fs::write(dir.join("c.cpp"), src).unwrap();
            compile(&dir, cc, &["-O0", "-g", flags[0], "c.cpp", "-o", "c"]);
            let path = dir.join("c");
            let path = path.to_str().unwrap();
            let placed = |members: Vec<Member>| -> Vec<(String, Option<u64>)> {
                members.into_iter().map(|m| (m.name, m.offset)).collect()
            };
            let (name, size, members) = type_layout(path, "Pt", 0).unwrap();
            assert_eq!((name.as_str(), size), ("Pt", Some(16)), "{version}");
            let want = [("x".to_string(), Some(0)), ("y".to_string(), Some(8))];
            assert_eq!(placed(members), want, "{version}");
            let (_, _, members) = type_layout(path, "Holder", 1).unwrap();
            let want = [
                ("tag", Some(0)),
                ("p", Some(8)),
                ("p.x", Some(8)),
                ("p.y", Some(16)),
            ]
            .map(|(n, o)| (n.to_string(), o));
            assert_eq!(placed(members), want, "{version}");
        }
    }

    /// A DWARF `version` (4 or 5) unit (`.debug_info`, `.debug_abbrev`) in byte order
    /// `endian`: a `tag` aggregate `T` of `size` bytes whose members, each named by one
    /// letter and typed `unsigned`, carry the given `DW_FORM_data1` attributes.
    fn aggregate_unit(
        endian: gimli::RunTimeEndian,
        version: u16,
        tag: gimli::DwTag,
        size: u8,
        members: &[(u8, &[(gimli::DwAt, u8)])],
    ) -> (Vec<u8>, Vec<u8>) {
        let byte = |v: u16| u8::try_from(v).expect("a one-byte ULEB128");
        // compile_unit, the aggregate (name, byte_size), base_type, then one per member.
        #[rustfmt::skip]
        let mut abbrev = vec![
            1, 0x11, 1, 0, 0,
            2, byte(tag.0), 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0,
            3, 0x24, 0, 0x03, 0x08, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0,
        ];
        for (i, (_, attrs)) in members.iter().enumerate() {
            // member, no children: name (string), type (ref4), then the attributes.
            let code = 4 + u8::try_from(i).unwrap();
            abbrev.extend([code, 0x0d, 0, 0x03, 0x08, 0x49, 0x13]);
            for (at, _) in attrs.iter() {
                abbrev.extend([byte(at.0), 0x0b]);
            }
            abbrev.extend([0, 0]);
        }
        abbrev.push(0);
        let big = endian == gimli::RunTimeEndian::Big;
        let u16_bytes = |v: u16| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let u32_bytes = |v: u32| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        // unit_length (patched below), the version, then DWARF 4's abbrev offset and
        // address size, or DWARF 5's DW_UT_compile, address size and abbrev offset.
        let mut info = vec![0u8; 4];
        info.extend(u16_bytes(version));
        if version >= 5 {
            info.extend([0x01, 8]);
            info.extend(u32_bytes(0));
        } else {
            info.extend(u32_bytes(0));
            info.push(8);
        }
        info.extend([1, 2, b'T', 0, size]);
        // Members refer to the base type (DW_FORM_ref4, from the unit's start): patched.
        let mut refs = Vec::new();
        for (i, (name, attrs)) in members.iter().enumerate() {
            info.extend([4 + u8::try_from(i).unwrap(), *name, 0]);
            refs.push(info.len());
            info.extend([0; 4]);
            info.extend(attrs.iter().map(|(_, v)| *v));
        }
        info.push(0);
        let base = u32::try_from(info.len()).unwrap();
        info.extend([3, b'u', 0, 4, 0x08]);
        info.push(0);
        for at in refs {
            info[at..at + 4].copy_from_slice(&u32_bytes(base));
        }
        let len = u32::try_from(info.len() - 4).unwrap();
        info[..4].copy_from_slice(&u32_bytes(len));
        (info, abbrev)
    }

    /// A member's `(name, offset, bit_offset, bit_size)`.
    type Placed<N> = (N, Option<u64>, Option<u64>, Option<u64>);

    /// Each member of `aggregate_unit`'s `T`, placed.
    fn aggregate_layout(
        endian: gimli::RunTimeEndian,
        version: u16,
        tag: gimli::DwTag,
        size: u8,
        members: &[(u8, &[(gimli::DwAt, u8)])],
    ) -> Vec<Placed<String>> {
        let (info, abbrev) = aggregate_unit(endian, version, tag, size, members);
        let dwarf = gimli::Dwarf::load(|id| -> Result<Reader<'_>> {
            let data: &[u8] = match id {
                gimli::SectionId::DebugInfo => &info,
                gimli::SectionId::DebugAbbrev => &abbrev,
                _ => &[],
            };
            Ok(gimli::EndianSlice::new(data, endian))
        })
        .unwrap();
        let (name, at_size, members) = find_type_layout(&dwarf, "T", 0, None)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!((name.as_str(), at_size), ("T", Some(u64::from(size))));
        members
            .into_iter()
            .map(|m| (m.name, m.offset, m.bit_offset, m.bit_size))
            .collect()
    }

    fn named(rows: &[Placed<&str>]) -> Vec<Placed<String>> {
        rows.iter()
            .map(|&(n, o, b, s)| (n.to_string(), o, b, s))
            .collect()
    }

    const ENDIANS: [gimli::RunTimeEndian; 2] =
        [gimli::RunTimeEndian::Little, gimli::RunTimeEndian::Big];

    /// gcc's DWARF 5 places a struct bitfield by `DW_AT_data_bit_offset` alone. DWARF
    /// counts it in the target's bit order (DWARF 5 D.2.8), so the byte holding the first
    /// bit is `bit / 8` on a big-endian target too: the same numbers on both (#662).
    #[test]
    fn dwarf5_bitfields_are_placed_on_either_endianness() {
        use gimli::{DW_AT_bit_size as BITS, DW_AT_data_bit_offset as DATA_BIT};
        for endian in ENDIANS {
            let got = aggregate_layout(
                endian,
                5,
                gimli::DW_TAG_structure_type,
                8,
                &[
                    (b'a', &[(BITS, 3), (DATA_BIT, 0)]),
                    (b'b', &[(BITS, 5), (DATA_BIT, 11)]),
                    (b'n', &[(gimli::DW_AT_data_member_location, 4)]),
                ],
            );
            let want = named(&[
                ("a", Some(0), Some(0), Some(3)),
                ("b", Some(1), Some(11), Some(5)),
                ("n", Some(4), None, None),
            ]);
            assert_eq!(got, want, "{endian:?}");
        }
    }

    /// `struct T { unsigned a : 3; unsigned b : 5; unsigned n; unsigned c : 4; }` as
    /// clang 14 writes it at DWARF 4 and 5 for x86_64, powerpc64 and s390x:
    /// `DW_AT_bit_offset` from the top of the storage unit at `DW_AT_data_member_location`.
    /// A big-endian target counts its bits from that top, so its positions match a
    /// little-endian one's (#662). A struct bitfield without a location (`d`, `e`) is at
    /// the start (DWARF 4 5.5.6, DWARF 5 5.7.6, #673): `d`'s storage unit is at 0, and
    /// `e`, with no bit attribute either, is at offset 0 with its bits unknown, as in a
    /// union.
    #[test]
    fn struct_bitfields_count_from_the_storage_unit_top() {
        use gimli::{
            DW_AT_bit_offset as FROM_MSB, DW_AT_bit_size as BITS, DW_AT_data_member_location as AT,
        };
        for version in [4, 5] {
            for endian in ENDIANS {
                let le = endian == gimli::RunTimeEndian::Little;
                let from_msb = |le_value: u8, be_value: u8| if le { le_value } else { be_value };
                let got = aggregate_layout(
                    endian,
                    version,
                    gimli::DW_TAG_structure_type,
                    12,
                    &[
                        (b'a', &[(BITS, 3), (FROM_MSB, from_msb(29, 0)), (AT, 0)]),
                        (b'b', &[(BITS, 5), (FROM_MSB, from_msb(24, 3)), (AT, 0)]),
                        (b'n', &[(AT, 4)]),
                        (b'c', &[(BITS, 4), (FROM_MSB, from_msb(28, 0)), (AT, 8)]),
                        (b'd', &[(BITS, 4), (FROM_MSB, from_msb(24, 4))]),
                        (b'e', &[(BITS, 4)]),
                    ],
                );
                let want = named(&[
                    ("a", Some(0), Some(0), Some(3)),
                    ("b", Some(0), Some(3), Some(5)),
                    ("n", Some(4), None, None),
                    ("c", Some(8), Some(64), Some(4)),
                    ("d", Some(0), Some(4), Some(4)),
                    ("e", Some(0), None, Some(4)),
                ]);
                assert_eq!(got, want, "DWARF {version} {endian:?}");
            }
        }
    }

    /// A union member without `DW_AT_data_member_location` is at offset 0 whatever bit
    /// attributes it has (#652, #662): gcc 12's `DW_AT_bit_offset` (`a`, `b`, from the
    /// storage unit's top: the union's first bit on either endianness), a lone
    /// `DW_AT_data_bit_offset` (`d`), or none (`e`, whose bits are unknown).
    #[test]
    fn union_members_without_a_location_are_at_offset_zero() {
        use gimli::{
            DW_AT_bit_offset as FROM_MSB, DW_AT_bit_size as BITS, DW_AT_data_bit_offset as DATA_BIT,
        };
        for version in [4, 5] {
            for endian in ENDIANS {
                let le = endian == gimli::RunTimeEndian::Little;
                let got = aggregate_layout(
                    endian,
                    version,
                    gimli::DW_TAG_union_type,
                    4,
                    &[
                        (b'a', &[(BITS, 3), (FROM_MSB, if le { 29 } else { 0 })]),
                        (b'b', &[(BITS, 7), (FROM_MSB, if le { 25 } else { 0 })]),
                        (b'd', &[(BITS, 4), (DATA_BIT, 0)]),
                        (b'e', &[(BITS, 2)]),
                        (b'n', &[]),
                    ],
                );
                let want = named(&[
                    ("a", Some(0), Some(0), Some(3)),
                    ("b", Some(0), Some(0), Some(7)),
                    ("d", Some(0), Some(0), Some(4)),
                    ("e", Some(0), None, Some(2)),
                    ("n", Some(0), None, None),
                ]);
                assert_eq!(got, want, "DWARF {version} {endian:?}");
            }
        }
    }

    /// A member that is not a bitfield, placed by `DW_AT_data_bit_offset` alone, is at
    /// that offset's byte (`p`), unknown when it is not a whole byte (`q`); with neither
    /// attribute it is at 0 (`z`) (#673).
    #[test]
    fn members_placed_by_a_data_bit_offset_alone_are_at_its_byte() {
        use gimli::DW_AT_data_bit_offset as DATA_BIT;
        for endian in ENDIANS {
            let got = aggregate_layout(
                endian,
                5,
                gimli::DW_TAG_structure_type,
                12,
                &[
                    (b'z', &[]),
                    (b'p', &[(DATA_BIT, 32)]),
                    (b'q', &[(DATA_BIT, 68)]),
                ],
            );
            let want = named(&[
                ("z", Some(0), None, None),
                ("p", Some(4), None, None),
                ("q", None, None, None),
            ]);
            assert_eq!(got, want, "{endian:?}");
        }
    }

    /// `type_layout` finds a C++ `class` (`DW_TAG_class_type`) as it finds a struct (#673).
    #[test]
    fn class_types_have_a_layout() {
        use gimli::DW_AT_data_member_location as AT;
        let got = aggregate_layout(
            gimli::RunTimeEndian::Little,
            5,
            gimli::DW_TAG_class_type,
            8,
            &[(b'a', &[(AT, 0)]), (b'b', &[(AT, 4)])],
        );
        let want = named(&[("a", Some(0), None, None), ("b", Some(4), None, None)]);
        assert_eq!(got, want);
    }
}

/// One struct/union member from DWARF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// The member's name; for a base class subobject, its class's type name. Members of an
    /// expanded member or base follow it after a dot (`hdr.len`, `Base.b0`).
    pub name: String,
    /// Bytes from the start of the outermost struct; `None` when DWARF placed the member
    /// with a location expression Petard does not evaluate (a bitfield's
    /// `DW_AT_data_bit_offset` still places it), a member that is not a bitfield at a
    /// `DW_AT_data_bit_offset` that is not a whole byte, a virtual base unless read from a
    /// live object's vtable ([`type_layout_live`]), or any member of an enclosing member
    /// or base whose own offset is `None`.
    pub offset: Option<u64>,
    pub size: Option<u64>,
    pub type_name: String,
    pub bit_size: Option<u64>,
    /// A bitfield's first bit from the start of the outermost struct, in the target's bit
    /// order (from each byte's most significant bit on a big-endian target).
    pub bit_offset: Option<u64>,
    /// How the bytes read as a scalar, from the base type's DW_AT_encoding (typedefs,
    /// const/volatile and enums followed); `None` for aggregates and arrays.
    pub kind: Option<ScalarKind>,
    /// `Some` for a C++ base class subobject (`DW_TAG_inheritance`, #698).
    pub base: Option<BaseKind>,
    /// For a data member of a class type that the DWARF shows is not POD for the purpose
    /// of layout (see [`not_layout_pod`]), its data size (see [`class_dsize`]): as a
    /// `[[no_unique_address]]` member, its tail padding past that may hold other
    /// subobjects (#741).
    pub dsize: Option<u64>,
}

/// How a base class subobject is inherited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseKind {
    /// At a fixed offset (`DW_AT_data_member_location`).
    Direct,
    /// `virtual`: where it sits depends on the most derived object, so its offset is read
    /// from the vtable at runtime: only [`type_layout_live`] gives one.
    Virtual,
}

/// How a scalar member's bytes are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarKind {
    Signed,
    Unsigned,
    Float,
    Pointer,
}

impl ScalarKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ScalarKind::Signed => "signed",
            ScalarKind::Unsigned => "unsigned",
            ScalarKind::Float => "float",
            ScalarKind::Pointer => "pointer",
        }
    }
}

/// The [`ScalarKind`] of the type at `offset`, following typedefs, qualifiers and enums,
/// and type unit stubs and references into type units or other units.
fn scalar_kind(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    offset: gimli::UnitOffset,
    depth: usize,
) -> Option<ScalarKind> {
    let die = unit.entry(offset).ok()?;
    if depth < 8 {
        if let Some((tu, to)) = signature_target(dwarf, unit, offset) {
            return scalar_kind(dwarf, &tu, to, depth + 1);
        }
    }
    let inner = || match die.attr_value(gimli::DW_AT_type) {
        Some(v) if depth < 8 => match resolve_ref(dwarf, unit, v)? {
            (None, o) => scalar_kind(dwarf, unit, o, depth + 1),
            (Some(other), o) => scalar_kind(dwarf, &other, o, depth + 1),
        },
        _ => None,
    };
    match die.tag() {
        gimli::DW_TAG_pointer_type
        | gimli::DW_TAG_reference_type
        | gimli::DW_TAG_rvalue_reference_type => Some(ScalarKind::Pointer),
        gimli::DW_TAG_typedef
        | gimli::DW_TAG_const_type
        | gimli::DW_TAG_volatile_type
        | gimli::DW_TAG_restrict_type
        | gimli::DW_TAG_atomic_type => inner(),
        // An enum's underlying type when given; C enums are `int` otherwise.
        gimli::DW_TAG_enumeration_type => inner().or(Some(ScalarKind::Signed)),
        gimli::DW_TAG_base_type => match die.attr_value(gimli::DW_AT_encoding)? {
            gimli::AttributeValue::Encoding(e) => match e {
                gimli::DW_ATE_signed | gimli::DW_ATE_signed_char => Some(ScalarKind::Signed),
                gimli::DW_ATE_unsigned
                | gimli::DW_ATE_unsigned_char
                | gimli::DW_ATE_boolean
                | gimli::DW_ATE_UTF => Some(ScalarKind::Unsigned),
                gimli::DW_ATE_float => Some(ScalarKind::Float),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// `(resolved name, byte size, members)` of a struct or union.
pub type TypeLayout = (String, Option<u64>, Vec<Member>);

/// Layout of a named struct, union or typedef to one, from the DWARF of `path`:
/// `(resolved name, byte size, members)`.
///
/// With `depth` > 0, members that are themselves structs or unions are followed by their own
/// members, `depth` levels deep, named `outer.inner` with offsets from the outer struct.
/// Anonymous struct/union members add their fields under the outer name, as C reads them.
/// Virtual bases have no offset: [`type_layout_live`] places them in a live object.
#[cfg(test)]
pub fn type_layout(path: &str, name: &str, depth: usize) -> Result<TypeLayout> {
    type_layout_live(path, name, depth, None)
}

/// What a live object's vtable says about one of its virtual bases (#709), read by a
/// [`VbaseReader`] from the vtable its vptr points into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VtableFacts {
    /// The virtual base's offset from the subobject holding the vptr (the Itanium C++ ABI's
    /// `*(ptrdiff_t *)(vptr - N)`).
    pub vbase_offset: i64,
    /// The vtable's offset-to-top (`vptr[-2]`): the start of the object it describes, from
    /// the subobject.
    pub offset_to_top: i64,
    /// The class of that object as its RTTI (`vptr[-1]`) names it, demangled
    /// (`n1::Diamond`), at 0, then each base class subobject of it and its offset from the
    /// object's start, read from the RTTI's base lists (a virtual base's offset from the
    /// live vtable of the subobject naming it). A repeated base appears at each offset.
    /// Shared between the virtual bases of one object, whose checks it keys (#741).
    pub subobjects: Arc<Vec<Subobject>>,
    /// For a construction vtable (`_ZTC`, while a constructor of a base runs), the class
    /// of the complete object being built and the offset in it of the base the RTTI names.
    pub construction: Option<(String, u64)>,
}

/// A base class subobject (or the object's own class, first) that a vtable's RTTI lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subobject {
    /// Demangled scoped class name.
    pub class: String,
    /// Offset from the start of the object the vtable describes.
    pub at: u64,
    /// Reached as a virtual base (its offset read from a vbase slot).
    pub virtual_base: bool,
    /// For a virtual base: the vptr stored at its offset is a genuine address point of a
    /// subobject there, in the same vtable group, with the object's RTTI.
    pub address_point: bool,
}

/// Reads a virtual base's vtable facts from a live object (#709). Given the offset of the
/// subobject whose class names the virtual base (from the start of the outermost object),
/// the bytes `N` below that subobject's vptr where its vtable holds the base's offset, and
/// the target's address size. `None` when the vptr does not lead to a well-formed vtable
/// address point (offset-to-top, then a typeinfo object, in one vtable symbol).
pub type VbaseReader<'r> = dyn Fn(u64, u64, u8) -> Option<VtableFacts> + 'r;

/// A [`VbaseReader`] with what placing virtual bases looks up, kept for one layout: class
/// sizes and extents by name, class names by DIE (read once per unit, #741), and the
/// checks of each vtable's subobject list (shared by all the virtual bases of one
/// object, #741).
struct Live<'r> {
    read: &'r VbaseReader<'r>,
    sizes: std::cell::RefCell<HashMap<String, Option<u64>>>,
    extents: std::cell::RefCell<HashMap<String, Option<Vec<Extent>>>>,
    objects: std::cell::RefCell<HashMap<usize, ObjectChecks>>,
    names: std::cell::RefCell<HashMap<gimli::UnitSectionOffset, ScopedNames>>,
}

/// The [`qualified_name`] of each struct, class and union of a unit, by DIE offset.
type ScopedNames = HashMap<gimli::UnitOffset, Option<String>>;

impl Live<'_> {
    /// The [`rtti_class_key`] of the class definition at `class` in `unit`, from its scoped
    /// name and template parameters; `None` for an anonymous class. Every class name of the
    /// unit is read in one walk of it (#741):
    /// each virtual base of a wide class looks up the keys of its own class and of the
    /// class naming it, and a walk per lookup made placing them quadratic.
    fn class_key_at<'a>(
        &self,
        dwarf: &gimli::Dwarf<Reader<'a>>,
        unit: &gimli::Unit<Reader<'a>>,
        class: gimli::UnitOffset,
    ) -> Option<String> {
        let name = self.qualified_name(dwarf, unit, class)?;
        Some(die_class_key(
            dwarf,
            unit,
            class,
            name.strip_prefix("::").unwrap_or(&name),
        ))
    }

    /// [`qualified_name`], from one walk of the unit for all its classes.
    fn qualified_name<'a>(
        &self,
        dwarf: &gimli::Dwarf<Reader<'a>>,
        unit: &gimli::Unit<Reader<'a>>,
        target: gimli::UnitOffset,
    ) -> Option<String> {
        let plain = unit.entry(target).ok().is_some_and(|e| {
            e.attr_value(gimli::DW_AT_specification).is_none()
                && matches!(
                    e.tag(),
                    gimli::DW_TAG_structure_type
                        | gimli::DW_TAG_class_type
                        | gimli::DW_TAG_union_type
                )
        });
        if !plain {
            return qualified_name(dwarf, unit, target);
        }
        let mut names = self.names.borrow_mut();
        let unit_names = names.entry(unit.header.offset()).or_insert_with(|| {
            let mut found = HashMap::new();
            walk_scopes(dwarf, unit, |e, path| {
                if matches!(
                    e.tag(),
                    gimli::DW_TAG_structure_type
                        | gimli::DW_TAG_class_type
                        | gimli::DW_TAG_union_type
                ) {
                    found.insert(e.offset(), qualified_from_path(path.to_vec()));
                }
                true
            });
            found
        });
        unit_names.get(&target).cloned().flatten()
    }
}

/// What [`place_virtual_base`] checks once per vtable subobject list (#741), whichever of
/// the object's virtual bases is placed: the list (kept, so that its address, the key,
/// stays its own), its `(class, offset)` pairs, and for each construction (`None`, or the
/// complete class being built and the offset in it) the virtual bases' offsets from the
/// complete object when they all pass the checks.
struct ObjectChecks {
    _list: Arc<Vec<Subobject>>,
    at: std::collections::HashSet<(String, u64)>,
    places: HashMap<Option<(String, u64)>, Option<Places>>,
}

/// The offsets of an object's virtual bases from the start of the complete object, by
/// class (see [`virtual_places`]).
type Places = std::rc::Rc<HashMap<String, i128>>;

/// [`type_layout`] of a live object: with `live`, each virtual base (and so its members)
/// is placed at the offset its vtable gives, read where gcc and clang's DWARF location
/// expression for the base says (see [`vbase_slot`]).
pub fn type_layout_live(
    path: &str,
    name: &str,
    depth: usize,
    live: Option<&VbaseReader<'_>>,
) -> Result<TypeLayout> {
    Ok(type_layout_with_graph(path, name, depth, live, None)?.0)
}

/// [`type_layout_live`] and, with `graph_depth`, the type as a [`dwarf_types::TypeGraph`]
/// built that many records deep, from one read of the DWARF (#445): `type_layout` of an
/// instance renders enums and strings with it. The graph is `None` when the name does
/// not lead to one.
pub fn type_layout_with_graph(
    path: &str,
    name: &str,
    depth: usize,
    live: Option<&VbaseReader<'_>>,
    graph_depth: Option<usize>,
) -> Result<(TypeLayout, Option<dwarf_types::TypeGraph>)> {
    let mut graph = None;
    let layout = with_dwarf(path, |dwarf| {
        let live = live.map(|read| Live {
            read,
            sizes: Default::default(),
            extents: Default::default(),
            objects: Default::default(),
            names: Default::default(),
        });
        let found = find_type_layout(dwarf, name, depth, live.as_ref())?;
        if let (Some(Ok((resolved, _, _))), Some(d)) = (&found, graph_depth) {
            graph = [name, resolved.as_str()]
                .into_iter()
                .find_map(|n| dwarf_types::graph_in(dwarf, n, d).ok().flatten()?.ok());
        }
        Ok(found)
    })?
        .ok_or_else(|| {
            anyhow!(
                "no struct, union or typedef `{name}` with members in the DWARF of {path} (built with -g?)"
            )
        })?
        // A name several DWARF types answer to is refused as such, not as unreadable DWARF.
        .map_err(|ambiguous| anyhow!(ambiguous))?;
    Ok((layout, graph))
}

/// A definition a requested type name may mean, as [`named_definitions`] finds it.
struct Definition {
    seq: usize,
    exact: bool,
    canonical: bool,
    typed: bool,
    /// Every constant of a nested class has the type and value written (#773).
    strict: bool,
    identity: ClassIdentity,
    name: String,
    size: String,
    unit: String,
}

/// The definitions of [`named_definitions`] a request takes: those whose DWARF name is
/// the request, else those that read as it with their constants' types, else those
/// that read alike, else any.
fn definition_tier(found: &[Definition]) -> Vec<&Definition> {
    if found.iter().any(|c| c.exact) {
        found.iter().filter(|c| c.exact).collect()
    } else if found.iter().any(|c| c.typed) {
        found.iter().filter(|c| c.typed).collect()
    } else if found.iter().any(|c| c.canonical) {
        found.iter().filter(|c| c.canonical).collect()
    } else {
        found.iter().collect()
    }
}

/// The one scoped name a `type_layout` request (`asked`, without its leading `::`) can
/// take a definition by, when there is one: a scoped request without template arguments
/// matches only a DIE whose scoped name it is ([`named_definitions`]), so the others
/// need not be read (#913). A request with template arguments also takes names that
/// read alike.
fn only_scoped_name(asked: &str, scoped: bool) -> Option<&str> {
    (scoped && !asked.contains('<')).then_some(asked)
}

/// Every struct, class or union definition the type name `name` may mean (see
/// [`find_type_layout`]), in walk order.
fn named_definitions(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    name: &str,
    memo: &ShapeMemo,
) -> Result<Vec<Definition>> {
    let asked = name.trim();
    // A leading `::` is the global scope: `::Node` is not `n1::Node`.
    let global = asked.starts_with("::");
    let asked = asked.strip_prefix("::").unwrap_or(asked);
    let scoped = global || outside_arguments(asked).contains("::");
    let last = last_component(asked);
    let templated = asked.contains('<');
    let canonical = canonical_if_template(asked);
    let typed_asked = typed_type_name(asked);
    let request = template_split(asked).map(|(head, args)| {
        let args: Vec<TemplateArg> = args.into_iter().map(name_arg).collect();
        (head, args)
    });
    let head = name_head(last);
    let own_name = |own: &str| match last.contains('<') {
        true => own.contains('<') && name_head(own) == head,
        false => own == last,
    };
    let mut found: Vec<Definition> = Vec::new();
    let instances = Instances::default();
    let mut seq = 0;
    // Whether a name with given template parameters answers the request, and as what it
    // reads, worked out once per name: the same class defined in many units repeats it.
    type Spelled = (String, String, Option<Vec<Option<Literal>>>);
    let mut read: HashMap<Spelled, Option<(bool, bool, String)>> = HashMap::new();
    for_each_named_definition(
        dwarf,
        &head,
        &own_name,
        scoped,
        only_scoped_name(asked, scoped),
        &mut |spelled, full, origin, u, offset| {
            seq += 1;
            let Ok(die) = u.entry(offset) else {
                return true;
            };
            let lits = template_literals(dwarf, u, offset, 0);
            let exact = spelled == asked;
            let key = (spelled.to_string(), full.to_string(), lits.clone());
            let reading = read.entry(key).or_insert_with(|| {
                let args = template_split(spelled)
                    .map(|(head, args)| (head, die_args(&args, lits.as_deref())));
                let alike = templated && canonical_type_name(spelled) == canonical;
                // Alike with the constants' types kept too (#773): clang's
                // `Box<X<L'a'> >` for `Box<X<L'a'>>`, not its `Box<X<97> >`.
                let typed = alike && typed_type_name(spelled) == typed_asked;
                let matches = exact
                    || match (&request, &args) {
                        (Some(req), Some(cand)) => asks_for(req, cand),
                        (None, _) => alike,
                        _ => false,
                    };
                // Listed by its scoped name, typed arguments spelled out: a name to ask by.
                let shown = match template_split(full) {
                    Some((head, args)) => {
                        spelled_template(head, &die_args(&args, lits.as_deref()), false)
                    }
                    None => full.to_string(),
                };
                matches.then_some((alike, typed, shown))
            });
            let Some((alike, typed, shown)) = reading.clone() else {
                return true;
            };
            // A name spelled otherwise than the request (gcc's untyped `Box<Gi<97> >`
            // for `Box<Gi<L'a'>>`) is taken only where each difference is checked
            // against the DWARF (#773): the `Gi<L'a'>` the request means, not the
            // `Gi<97>` of another layout.
            let check =
                |check| spelling_verified(dwarf, asked, spelled, u, offset, check, 0, &instances);
            if !exact && !check(Check::Differences) {
                return true;
            }
            // Spelled alike, but shown to be another class: gcc's `Box<Gw<97> >` holding
            // the `wchar_t` `Gw<97>` is not `Box<Gw<97>>` where an `int` `Gw<97>` is
            // defined.
            if !check(Check::Contradiction) {
                return true;
            }
            let strict = check(Check::Strict);
            let size = die
                .attr_value(gimli::DW_AT_byte_size)
                .and_then(|v| v.udata_value());
            let size = match size {
                Some(n) => format!("{n} bytes"),
                None => "size unknown".to_string(),
            };
            found.push(Definition {
                seq,
                exact,
                canonical: alike,
                typed,
                strict,
                identity: (class_shape(dwarf, u, &die, memo), lits),
                name: shown,
                size,
                unit: unit_label(dwarf, origin),
            });
            true
        },
    )?;
    Ok(found)
}

/// How many class arguments deep a name spelled otherwise than the request is checked
/// (#773); a difference deeper is refused. Arguments spelled alike need no check.
const MAX_VERIFIED_DEPTH: usize = 16;

/// The constants of a template's instances at one argument, by the name asked and the
/// argument, gathered once per lookup.
type Instances = std::cell::RefCell<HashMap<(String, usize), Vec<Literal>>>;

/// Whether two spellings name one type by the language's rules alone: alike but for
/// whitespace, or in [`typed_type_name`] form, which keeps each constant's type
/// (`const int` and `int const`), its constants spelled alike: gcc's untyped `97` may
/// hold a `wchar_t`, so it is not `(int)97`.
fn alike_spelling(a: &str, b: &str) -> bool {
    let (sa, sb) = (spaced(a), spaced(b));
    sa == sb || constants(&sa) == constants(&sb) && typed_type_name(a) == typed_type_name(b)
}

/// The constants a name's template arguments spell, in order, as written.
fn constants(name: &str) -> Vec<&str> {
    name.split(['<', '>', ','])
        .map(str::trim)
        .filter(|p| p.starts_with('(') || p.contains('\'') || literal_arg(p).is_some())
        .collect()
}

/// A name with whitespace only where two words meet: `Box<Gi<97> >` is `Box<Gi<97>>`.
fn spaced(name: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(name.len());
    let mut gap = false;
    for c in name.trim().chars() {
        if c.is_whitespace() {
            gap = true;
            continue;
        }
        if gap && word(c) && out.chars().next_back().is_some_and(word) {
            out.push(' ');
        }
        gap = false;
        out.push(c);
    }
    out
}

/// A class's template parameters as [`spelling_verified`] reads them.
enum Param<'a> {
    /// A type parameter and the type it holds, where it is (`None`: in the class's unit).
    Type(Option<Box<(Option<gimli::Unit<Reader<'a>>>, gimli::UnitOffset)>>),
    /// A value parameter: its constant, when read, and its builtin type's name.
    Value(Option<Literal>, Option<String>),
    /// A template template parameter.
    Template,
}

/// The template parameters of the class definition at `offset`, in order (those of its
/// declaration in the same unit when it writes none). `None` with a parameter pack, or
/// parameters written in another unit: they are not matched to the arguments.
fn template_params<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    hops: usize,
) -> Option<Vec<Param<'a>>> {
    let mut tree = unit.entries_tree(Some(offset)).ok()?;
    let root = tree.root().ok()?;
    let spec = root.entry().attr_value(gimli::DW_AT_specification);
    let mut children = root.children();
    let mut out = Vec::new();
    while let Some(child) = children.next().ok()? {
        let e = child.entry();
        match e.tag() {
            gimli::DW_TAG_template_type_parameter => out.push(Param::Type(
                e.attr_value(gimli::DW_AT_type)
                    .and_then(|v| resolve_ref(dwarf, unit, v))
                    .map(Box::new),
            )),
            gimli::DW_TAG_template_value_parameter => out.push(Param::Value(
                value_literal(dwarf, unit, e),
                value_type_name(dwarf, unit, e),
            )),
            gimli::DW_TAG_GNU_template_template_param => out.push(Param::Template),
            gimli::DW_TAG_GNU_template_parameter_pack => return None,
            _ => {}
        }
    }
    if !out.is_empty() || hops >= 4 {
        return Some(out);
    }
    match resolve_ref(dwarf, unit, spec?)? {
        (None, o) => template_params(dwarf, unit, o, hops + 1),
        (Some(_), _) => None,
    }
}

/// How [`spelling_verified`] reads a definition's name against the request's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    /// Every difference in spelling shown by the DWARF; what is spelled alike taken.
    Differences,
    /// For narrowing among alike classes: fails only where the DWARF shows a constant
    /// of another type or value than written; what cannot be read passes.
    Strict,
    /// Only whether the DWARF shows a constant spelled alike to be another: an untyped
    /// `97` held as gcc's `wchar_t` `Gw<97>` where an `int` `Gw<97>` is defined.
    Contradiction,
}

impl Check {
    /// What an argument that cannot be checked counts as.
    fn unknown(self) -> bool {
        self != Check::Differences
    }
}

/// Whether the class definition at `offset`, named `spelled`, is the class the request
/// `asked` spells (#773), as `check` says. With [`Check::Differences`], where the two
/// are spelled alike (whitespace aside) nothing is checked; where they differ, the
/// difference must be shown by the DWARF, or the definition is refused. A difference in
/// a constant is checked against the class's `DW_TAG_template_value_parameter` (at the
/// top, [`asks_for`] compared it; below, see [`nested_constant`]), one in a type
/// argument through the `DW_TAG_template_type_parameter`'s type: `const`/`volatile`,
/// pointers, references and arrays to what they are built from, a class to its own
/// arguments, as deep as [`MAX_VERIFIED_DEPTH`]. Anything else spelled otherwise is
/// refused: arguments of a scope (`Gq<L'a'>::N`, `Outer<Gi<L'a'>>::Inner`), a parameter
/// pack, a function type. Two spellings that hold no template argument (`long` and
/// `long int`) are alike as [`canonical_type_name`] reads them.
#[allow(clippy::too_many_arguments)]
fn spelling_verified<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    asked: &str,
    spelled: &str,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    check: Check,
    nest: usize,
    instances: &Instances,
) -> bool {
    let unknown = check.unknown();
    if check == Check::Differences && alike_spelling(asked, spelled) {
        return true;
    }
    if !asked.contains('<') && !spelled.contains('<') {
        return unknown || canonical_type_name(asked) == canonical_type_name(spelled);
    }
    if nest >= MAX_VERIFIED_DEPTH {
        return unknown;
    }
    let (la, lc) = (last_component(asked), last_component(spelled));
    let (pa, pc) = (
        &asked[..asked.len() - la.len()],
        &spelled[..spelled.len() - lc.len()],
    );
    // The scopes a class is in are not checked against the DWARF: spelled alike or
    // refused. A request without one names the class in any scope.
    let scope = match pa.contains('<') || pc.contains('<') {
        _ if nest == 0 && pa.trim().is_empty() => true,
        true => check != Check::Strict && spaced(pa) == spaced(pc),
        false => canonical_type_name(pa) == canonical_type_name(pc),
    };
    if !scope {
        return unknown;
    }
    let (Some((ha, ra)), Some((hc, rc))) = (template_split(la), template_split(lc)) else {
        return unknown
            || (!la.contains('<')
                && !lc.contains('<')
                && canonical_type_name(la) == canonical_type_name(lc));
    };
    // Arguments with no class in them pass a check that counts the unreadable as
    // passing at the top: there each constant is the lookup's (see `asks_for`).
    if spaced(ha) != spaced(hc)
        || ra.len() != rc.len()
        || unknown && nest == 0 && !ra.iter().chain(&rc).any(|x| x.contains('<'))
    {
        return unknown;
    }
    let alike = |a: &str, c: &str| check == Check::Differences && alike_spelling(a, c);
    // At the top, constants spelled otherwise are the lookup's to read: nothing in
    // the parameters is needed when the rest is spelled alike.
    if nest == 0
        && ra
            .iter()
            .zip(&rc)
            .all(|(a, c)| literal_arg(a).is_some() && literal_arg(c).is_some() || alike(a, c))
    {
        return true;
    }
    let params = template_params(dwarf, unit, offset, 0).filter(|p| p.len() == ra.len());
    // Without the parameters, constants are as the lookup read them at the top (see
    // `asks_for`) and spelled alike below it.
    let Some(params) = params else {
        return unknown
            || ra
                .iter()
                .zip(&rc)
                .all(|(a, c)| alike(a, c) || nest == 0 && literal_arg(a).is_some());
    };
    let leaf = |a: &str, c: &str| {
        unknown
            || (!a.contains('<')
                && !c.contains('<')
                && canonical_type_name(a) == canonical_type_name(c))
    };
    ra.iter()
        .zip(&rc)
        .zip(&params)
        .enumerate()
        .all(|(at, ((a, c), p))| {
            if alike(a, c) {
                return true;
            }
            match (literal_arg(a), p) {
                (Some(l), Param::Value(Some(h), _)) => {
                    nest == 0 || nested_constant(dwarf, asked, at, &l, h, check, instances)
                }
                // At the top the lookup read the constant (see `asks_for`).
                (Some(_), Param::Value(None, _)) if nest == 0 => true,
                (Some(_), _) => unknown,
                // A constant not read as one (`(E)1`, `(unsigned __int128)-1`) is alike
                // as spelled; below the top, one cast to a builtin type must have that
                // type in the class.
                (None, Param::Value(h, ty)) => {
                    let cast = a
                        .trim()
                        .strip_prefix('(')
                        .and_then(|r| r.find(')').map(|e| canonical_type_name(&r[..e])))
                        .filter(|t| {
                            !t.is_empty() && t.split(' ').all(|w| LITERAL_TYPE_WORDS.contains(&w))
                        });
                    let typed = match (nest, cast) {
                        (0, _) | (_, None) => true,
                        (_, Some(t)) => {
                            h.as_ref().and_then(|h| h.ty.as_ref()).or(ty.as_ref()) == Some(&t)
                        }
                    };
                    unknown || (typed && literal_arg(c).is_none() && leaf(a, c))
                }
                (None, Param::Template) => leaf(a, c),
                (None, Param::Type(_)) if !a.contains('<') && !c.contains('<') => leaf(a, c),
                (None, Param::Type(Some(held))) => {
                    let (other, to) = &**held;
                    let u = other.as_ref().unwrap_or(unit);
                    type_verified(dwarf, a, c, u, *to, check, nest + 1, instances)
                }
                (None, Param::Type(None)) => unknown,
            }
        })
}

/// Whether the type at `at` in `unit`, a template type argument the request spells `a`
/// and the definition's name `c`, is the type `a` names (see [`spelling_verified`]).
#[allow(clippy::too_many_arguments)]
fn type_verified<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    a: &str,
    c: &str,
    unit: &gimli::Unit<Reader<'a>>,
    at: gimli::UnitOffset,
    check: Check,
    nest: usize,
    instances: &Instances,
) -> bool {
    let unknown = check.unknown();
    if check == Check::Differences && alike_spelling(a, c) {
        return true;
    }
    // A function type or member pointer (`(` outside template arguments) is not
    // taken apart.
    if nest >= MAX_VERIFIED_DEPTH
        || outside_arguments(a).contains('(')
        || outside_arguments(c).contains('(')
    {
        return unknown;
    }
    let (qa, a) = qualifiers(a);
    let (qc, c) = qualifiers(c);
    if qa != qc {
        return unknown;
    }
    let (other, at) = unqualified_target(dwarf, unit, None, at);
    let u = other.as_ref().unwrap_or(unit);
    let Ok(die) = u.entry(at) else {
        return unknown;
    };
    // What a pointer, reference or array is built from.
    let inner = |die: &gimli::DebuggingInformationEntry<Reader<'a>>, a: &str, c: &str| {
        let Some((o, to)) = die
            .attr_value(gimli::DW_AT_type)
            .and_then(|v| resolve_ref(dwarf, u, v))
        else {
            return unknown;
        };
        let w = o.as_ref().unwrap_or(u);
        type_verified(
            dwarf,
            a.trim_end(),
            c.trim_end(),
            w,
            to,
            check,
            nest + 1,
            instances,
        )
    };
    for (suffix, tag) in [
        ("&&", gimli::DW_TAG_rvalue_reference_type),
        ("&", gimli::DW_TAG_reference_type),
        ("*", gimli::DW_TAG_pointer_type),
    ] {
        if a.ends_with(suffix) || c.ends_with(suffix) {
            let (Some(ea), Some(ec)) = (a.strip_suffix(suffix), c.strip_suffix(suffix)) else {
                return unknown;
            };
            return match die.tag() == tag {
                true => inner(&die, ea, ec),
                false => unknown,
            };
        }
    }
    if a.ends_with(']') || c.ends_with(']') {
        let bounds = |t: &str| {
            let mut start = t.len();
            while t[..start].trim_end().ends_with(']') {
                match t[..start].rfind('[') {
                    Some(open) => start = open,
                    None => return None,
                }
            }
            Some(start)
        };
        let (Some(sa), Some(sc)) = (bounds(a), bounds(c)) else {
            return unknown;
        };
        return match spaced(&a[sa..]) == spaced(&c[sc..]) && die.tag() == gimli::DW_TAG_array_type {
            true => inner(&die, &a[..sa], &c[..sc]),
            false => unknown,
        };
    }
    let class = matches!(
        die.tag(),
        gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type
    );
    match class && die.attr_value(gimli::DW_AT_declaration).is_none() {
        true => spelling_verified(dwarf, a, c, u, at, check, nest, instances),
        false => unknown,
    }
}

/// A type name's outermost `const` and `volatile` (as a set: `const` 1, `volatile` 2),
/// and the name without them (`const Gi<97>`, `Gi<97> const`, `Gi<97>* const`).
fn qualifiers(name: &str) -> (u8, &str) {
    let mut s = name.trim();
    let mut set = 0;
    loop {
        let before = s;
        for (q, bit) in [("const", 1), ("volatile", 2)] {
            if let Some(r) = s.strip_prefix(q).filter(|r| r.starts_with([' ', '\t'])) {
                s = r.trim_start();
                set |= bit;
            }
            if let Some(r) = s
                .strip_suffix(q)
                .filter(|r| r.ends_with([' ', '\t', '>', '*', '&']))
            {
                s = r.trim_end();
                set |= bit;
            }
        }
        if s == before {
            return (set, s);
        }
    }
}

/// Whether a nested class's constant `h`, at argument `at` of the class the request
/// names `name`, is the constant `l` the request writes there (#773). DWARF does not
/// say whether the parameter has a type (`template <int V>`) or takes any (`template
/// <auto V>`), so the constant must have the type written (an untyped integer the
/// `int`, else `long`, else `__int128`, C++ gives it) and its value. With
/// [`Check::Differences`], an integer cast to an integer type of the held integer
/// constant's value is taken too (`I<(short)97>` for an `int` `I<97>`, as before #773
/// when such casts were dropped), unless an instance of the template with the other
/// arguments alike has a constant of another type there, which shows the parameter
/// takes any. With [`Check::Contradiction`], only an untyped constant held in another
/// type where an instance has it in its own type is refused.
fn nested_constant(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    name: &str,
    at: usize,
    l: &Literal,
    h: &Literal,
    check: Check,
    instances: &Instances,
) -> bool {
    let plain = |ty: &str| {
        integer_width(ty).is_some()
            && !matches!(ty, "wchar_t" | "char8_t" | "char16_t" | "char32_t")
    };
    let Some(ht) = h.ty.as_deref() else {
        return check.unknown();
    };
    match l.ty.as_deref() {
        None => {
            let natural = if i32::try_from(l.value).is_ok() {
                "int"
            } else if i64::try_from(l.value).is_ok() {
                "long"
            } else {
                "__int128"
            };
            match check {
                Check::Contradiction => {
                    ht == natural
                        || l.value != h.value
                        || !instance_constants(dwarf, name, at, instances)
                            .iter()
                            .any(|x| x.ty.as_deref() == Some(natural) && x.value == l.value)
                }
                Check::Strict => ht == natural && l.value == h.value,
                // An unsuffixed integer held as another plain integer type
                // (`3` for `3UL`, `-1` for `(short)-1`) is taken, as before,
                // while no instance holds a constant of another type there.
                Check::Differences => {
                    l.value == h.value
                        && (ht == natural
                            || plain(ht)
                                && !instance_constants(dwarf, name, at, instances)
                                    .iter()
                                    .any(|x| x.ty.as_deref().is_some_and(|y| y != ht)))
                }
            }
        }
        Some(t) if t == ht => {
            let value = match h.bits.or_else(|| integer_width(t)) {
                Some((bits, signed)) => wrap_to(l.value, bits, signed),
                None => l.value,
            };
            check == Check::Contradiction || value == h.value
        }
        Some(t) => match check {
            Check::Contradiction => true,
            Check::Strict => false,
            Check::Differences => {
                plain(t)
                    && plain(ht)
                    && l.value == h.value
                    && !instance_constants(dwarf, name, at, instances)
                        .iter()
                        .any(|x| x.ty.as_deref().is_some_and(|y| y != ht))
            }
        },
    }
}

/// The constants the instances of the template `name` instantiates have at argument
/// `at`, of those whose other arguments read as `name`'s (see [`nested_constant`]).
fn instance_constants(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    name: &str,
    at: usize,
    instances: &Instances,
) -> Vec<Literal> {
    let key = (name.to_string(), at);
    if let Some(known) = instances.borrow().get(&key) {
        return known.clone();
    }
    let asked = name.trim();
    let global = asked.starts_with("::");
    let asked = asked.strip_prefix("::").unwrap_or(asked);
    let scoped = global || outside_arguments(asked).contains("::");
    let mut found = Vec::new();
    if let Some((_, req)) = template_split(asked) {
        let head = name_head(last_component(asked));
        let own_name = |own: &str| own.contains('<') && name_head(own) == head;
        let walked = for_each_named_definition(
            dwarf,
            &head,
            &own_name,
            scoped,
            None,
            &mut |spelled, _, _, u, offset| {
                let Some((_, args)) = template_split(spelled) else {
                    return true;
                };
                let others_alike = args.len() == req.len()
                    && (0..args.len())
                        .filter(|&k| k != at)
                        .all(|k| canonical_type_name(args[k]) == canonical_type_name(req[k]));
                if others_alike {
                    let lits = template_literals(dwarf, u, offset, 0);
                    if let Some(l) = lits
                        .as_ref()
                        .and_then(|l| l.get(at))
                        .and_then(|l| l.clone())
                    {
                        found.push(l);
                    }
                }
                true
            },
        );
        // Unreadable DWARF takes no conversion: a constant of no type stands for it.
        if walked.is_err() {
            found.push(Literal {
                ty: Some(String::new()),
                value: 0,
                bits: None,
            });
        }
    }
    instances.borrow_mut().insert(key, found.clone());
    found
}

/// The type a type reference `(other, at)` from `unit` names once typedefs, type unit
/// stubs, `const` and `volatile` are passed: its unit (when not `unit`) and offset.
fn unqualified_target<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    mut other: Option<gimli::Unit<Reader<'a>>>,
    mut at: gimli::UnitOffset,
) -> (Option<gimli::Unit<Reader<'a>>>, gimli::UnitOffset) {
    for _ in 0..8 {
        let base = other.as_ref().unwrap_or(unit);
        let (target, to) = layout_target(dwarf, base, at);
        if target.is_some() {
            other = target;
        }
        at = to;
        let u = other.as_ref().unwrap_or(unit);
        let next = match u.entry(at) {
            Ok(die)
                if matches!(
                    die.tag(),
                    gimli::DW_TAG_const_type | gimli::DW_TAG_volatile_type
                ) =>
            {
                die.attr_value(gimli::DW_AT_type)
                    .and_then(|v| resolve_ref(dwarf, u, v))
            }
            _ => None,
        };
        match next {
            Some((Some(o), to)) => (other, at) = (Some(o), to),
            Some((None, to)) => at = to,
            None => break,
        }
    }
    (other, at)
}

/// The struct, class or union definition a `type_layout` / `write_memory` `type` names
/// (#757). Every definition the name could mean is gathered: one whose DWARF name is the
/// request (scoped, `n1::L`, when the request is), else one whose name reads alike
/// ([`canonical_type_name`], #718), and a template argument the request spells with a
/// type (`A<(short)97>`, `A<'a'>`, `A<97u>`) must have that type and value in the
/// definition's `DW_TAG_template_value_parameter`, which tells apart the classes gcc
/// names alike (`A<97>` for the `int`, `short` and `signed char` 97 of a
/// `template <auto V>`). An untyped integer (`A<97>`) matches a parameter of any type
/// with that value. Definitions that differ in their size, members or template
/// parameters are refused, listing them as they can be asked for; the same class in
/// several units or type units is one.
fn find_type_layout<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    name: &str,
    depth: usize,
    live: Option<&Live<'_>>,
) -> Result<Option<std::result::Result<TypeLayout, String>>> {
    let asked = name.trim();
    let global = asked.starts_with("::");
    let asked = asked.strip_prefix("::").unwrap_or(asked);
    let scoped = global || outside_arguments(asked).contains("::");
    let head = name_head(last_component(asked));
    let last = last_component(asked);
    let own_name = |own: &str| match last.contains('<') {
        true => own.contains('<') && name_head(own) == head,
        false => own == last,
    };
    let memo = ShapeMemo::default();
    let found = named_definitions(dwarf, name, &memo)?;
    let mut tier = definition_tier(&found);
    let kinds_of = |tier: &[&Definition]| {
        let identities: Vec<&ClassIdentity> = tier.iter().map(|c| &c.identity).collect();
        distinct_kinds(&identities)
    };
    // Classes named alike told apart by the constants of the classes they hold (#773):
    // gcc's `Box<Q<-1> >` holding an `int` `Q` is `Box<Q<-1>>`, the one holding a
    // `long` `Q` is not.
    if kinds_of(&tier).len() > 1 {
        let strict: Vec<&Definition> = tier.iter().copied().filter(|c| c.strict).collect();
        if !strict.is_empty() && kinds_of(&strict).len() < kinds_of(&tier).len() {
            tier = strict;
        }
    }
    let Some(first) = tier.first().copied() else {
        return Ok(None);
    };
    let kinds: Vec<&Definition> = kinds_of(&tier).into_iter().map(|i| tier[i]).collect();
    if kinds.len() > 1 {
        // Entries of one name are told apart by the unit that defines them, too: shown,
        // not requestable.
        // A class at global scope is listed with the leading `::` that asks for it alone
        // (`::Node`, `Outer::Node`) when any type of its name is defined in another scope,
        // listed here or not: without it, the name would ask for those too.
        let scoped_name = |n: &str| outside_arguments(n).contains("::");
        let mut elsewhere = kinds.iter().any(|k| scoped_name(&k.name));
        if !elsewhere {
            for_each_named_type(dwarf, &head, &mut |n, full, _, _| {
                elsewhere |= name_head(n) == head && full.is_some_and(scoped_name);
                !elsewhere
            })?;
        }
        let mut repeated = false;
        let listed: Vec<String> = kinds
            .iter()
            .map(|k| {
                let shown = match elsewhere && !scoped_name(&k.name) {
                    true => format!("::{}", k.name),
                    false => k.name.clone(),
                };
                match kinds.iter().filter(|o| o.name == k.name).count() {
                    1 => format!("{shown} ({})", k.size),
                    _ => {
                        repeated = true;
                        format!("{shown} ({}, {})", k.size, k.unit)
                    }
                }
            })
            .collect();
        let unselectable = match repeated {
            true => {
                "; entries listed under one name from different units (two definitions \
                 of one class, an ODR violation) cannot be selected by name"
            }
            false => "",
        };
        return Ok(Some(Err(format!(
            "`{name}` names {} different types in the DWARF: {}. Ask for one by its \
             scoped name as listed (`n1::Node`), or, for classes the compiler named \
             alike, with typed template arguments (`A<(short)97>`){unselectable}",
            kinds.len(),
            listed.join(", ")
        ))));
    }
    // Lay out the chosen definition, found again in the same walk.
    let chosen = first.seq;
    let mut seq = 0;
    let mut out: Option<Result<TypeLayout>> = None;
    for_each_named_definition(
        dwarf,
        &head,
        &own_name,
        scoped,
        only_scoped_name(asked, scoped),
        &mut |spelled, _, _, u, offset| {
            seq += 1;
            if seq != chosen {
                return true;
            }
            out = Some(lay_out(dwarf, u, offset, spelled, depth, live));
            false
        },
    )?;
    out.transpose().map(|layout| layout.map(Ok))
}

/// What tells one class definition from another: its [`ClassShape`] and its template
/// value parameters, each `None` when the producer did not write it.
type ClassIdentity = (ClassShape, Option<Vec<Option<Literal>>>);

/// The different classes among definitions of one name, each by the index of its first
/// definition in `ids`, whatever their order (#769). Definitions of one shape are one
/// class when their template value parameters do not disagree (producers leave out
/// different parameters: gcc writes no `bool` value parameter for `_Storage<int, true>`,
/// clang does). Not disagreeing is not transitive (one listing no parameter is alike to
/// `true` and to `false`), so when two of one shape disagree, none of that shape is
/// merged: each set of parameters written is its own entry. Only definitions of one
/// shape are ever merged.
fn distinct_kinds(ids: &[&ClassIdentity]) -> Vec<usize> {
    let mut shapes: Vec<Vec<usize>> = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        match shapes.iter_mut().find(|g| ids[g[0]].0 == id.0) {
            Some(g) => g.push(i),
            None => shapes.push(vec![i]),
        }
    }
    let mut kinds = Vec::new();
    for g in shapes {
        let agree = g.iter().enumerate().all(|(n, &a)| {
            g[n + 1..]
                .iter()
                .all(|&b| !literals_conflict(&ids[a].1, &ids[b].1))
        });
        if agree {
            kinds.push(g[0]);
            continue;
        }
        let mut written: Vec<usize> = Vec::new();
        for &i in &g {
            if !written.iter().any(|&k| ids[k].1 == ids[i].1) {
                written.push(i);
            }
        }
        kinds.extend(written);
    }
    kinds.sort_unstable();
    kinds
}

/// The unit a definition comes from, for telling apart two of one name: its compile
/// unit's name (the source file), else where the unit is.
fn unit_label(dwarf: &gimli::Dwarf<Reader<'_>>, unit: &gimli::Unit<Reader<'_>>) -> String {
    let named = unit
        .entry(unit.header.root_offset())
        .ok()
        .and_then(|root| die_name(dwarf, unit, &root));
    match (named, in_types(unit)) {
        (Some(n), _) => format!("from {n}"),
        (None, true) => format!(
            "from the type unit at .debug_types+0x{:x}",
            unit.header.offset().0
        ),
        (None, false) => format!(
            "from the unit at .debug_info+0x{:x}",
            unit.header.offset().0
        ),
    }
}

/// The layout of the class definition at `offset` in `u`, asked for as `spelled`.
fn lay_out<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    u: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    spelled: &str,
    depth: usize,
    live: Option<&Live<'_>>,
) -> Result<TypeLayout> {
    let die = u.entry(offset)?;
    let size = die
        .attr_value(gimli::DW_AT_byte_size)
        .and_then(|v| v.udata_value());
    let resolved = die_name(dwarf, u, &die).unwrap_or_else(|| spelled.to_string());
    let anchor = Anchor::new(dwarf, u, offset, Some(0), size, live, false);
    let mut members = Vec::new();
    collect_members(
        dwarf,
        u,
        offset,
        "",
        Some(0),
        depth,
        live,
        &anchor,
        &mut members,
    )?;
    Ok((resolved, size, members))
}

/// What [`for_each_named_definition`] calls with each definition: the name it was
/// found by, its scoped name, the unit of the DIE naming it, the definition's unit and
/// offset; `false` stops the walk.
type DefinitionVisit<'v, 'a> = dyn FnMut(&str, &str, &gimli::Unit<Reader<'a>>, &gimli::Unit<Reader<'a>>, gimli::UnitOffset) -> bool
    + 'v;

/// Each struct, class or union definition that a struct, class, union or typedef DIE
/// leads to (following typedefs and type unit stubs) when its own name has the head
/// `head` (before any `<`, spaces dropped) and passes `own`, in the order of
/// [`for_each_named_type`]. `visit` gets the DIE's name (scoped, `n1::L`, with
/// `scoped`), its scoped name, the unit holding that DIE, and the definition's unit and
/// offset, and returns `false` to stop. With `only`, just the DIEs of that scoped name
/// ([`only_scoped_name`]).
fn for_each_named_definition<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    head: &str,
    own: &dyn Fn(&str) -> bool,
    scoped: bool,
    only: Option<&str>,
    visit: &mut DefinitionVisit<'_, 'a>,
) -> Result<()> {
    for_each_named_type_as(dwarf, head, only, &mut |name, full, unit, at| {
        if !own(name) {
            return true;
        }
        let spelled = match (scoped, full) {
            (true, Some(p)) => p.to_string(),
            (true, None) => return true,
            (false, _) => name.to_string(),
        };
        let full = full.unwrap_or(name);
        // A typedef points at the struct, a type unit stub at its type unit; a forward
        // declaration has no members.
        let (other, offset) = layout_target(dwarf, unit, at);
        let u = other.as_ref().unwrap_or(unit);
        let Ok(die) = u.entry(offset) else {
            return true;
        };
        if die.attr_value(gimli::DW_AT_declaration).is_some()
            || !matches!(
                die.tag(),
                gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type
            )
        {
            return true;
        }
        visit(&spelled, full, unit, u, offset)
    })
}

/// What [`for_each_named_type`] calls with each DIE: its own name, its scoped name
/// (`None` when a scope has no name), its unit and offset; `false` stops.
type NamedTypeVisit<'v, 'a> =
    dyn FnMut(&str, Option<&str>, &gimli::Unit<Reader<'a>>, gimli::UnitOffset) -> bool + 'v;

/// Each named struct, class, union or typedef DIE (a definition, a typedef, or a type
/// unit stub; not a bare declaration) whose own name has the head `head`: `.debug_info`
/// (with DWARF 5 type units), then DWARF 4 `.debug_types`, where gcc's
/// -fdebug-types-section leaves the only definition of a type. Read through the file's
/// [`TypeNameIndex`] when a lookup over it is running, so only those DIEs are touched
/// (#757); else by walking every unit, which visits the same DIEs (#808): a nameless type
/// unit stub (clang's, standing for a class in a type unit) is a scope there, not a type
/// of its own, as the index has it.
fn for_each_named_type<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    head: &str,
    visit: &mut NamedTypeVisit<'_, 'a>,
) -> Result<()> {
    for_each_named_type_as(dwarf, head, None, visit)
}

/// [`for_each_named_type`] for the DIEs whose scoped name is `scoped` alone, when given:
/// the index skips the others before reading their unit (#913: `big::S15000::In` among
/// 30000 classes named `In`, each in its own type unit).
fn for_each_named_type_as<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    head: &str,
    scoped: Option<&str>,
    visit: &mut NamedTypeVisit<'_, 'a>,
) -> Result<()> {
    if let Some(index) = OpenDwarf::type_names(dwarf).filter(|i| i.complete) {
        let mut units: Vec<((bool, usize), gimli::Unit<Reader<'a>>)> = Vec::new();
        for at in index.named(head) {
            let full = index.full_name(at.step);
            if scoped.is_some_and(|s| full.as_deref() != Some(s)) {
                continue;
            }
            #[cfg(test)]
            NAMED_TYPE_READS.with(|n| n.set(n.get() + 1));
            let key = (at.in_types, at.unit);
            let i = match units.iter().position(|(k, _)| *k == key) {
                Some(i) => i,
                None => {
                    let Some(unit) = index.unit_at(dwarf, at.in_types, at.unit) else {
                        continue;
                    };
                    units.push((key, unit));
                    units.len() - 1
                }
            };
            let unit = &units[i].1;
            let Ok(e) = unit.entry(at.die) else {
                continue;
            };
            let Some(name) = die_name(dwarf, unit, &e) else {
                continue;
            };
            if !visit(&name, full.as_deref(), unit, at.die) {
                return Ok(());
            }
        }
        return Ok(());
    }
    let mut each = |unit: gimli::Unit<Reader<'a>>| {
        let mut go = true;
        // The scoped names of the definitions outside their scope (gcc's DWARF 4 type
        // units) that the current DIE is in or is, by depth: they and the classes they
        // hold are named after the declaration's scope, as the index names them (#913).
        let mut moved: Vec<(usize, String)> = Vec::new();
        walk_scopes(dwarf, &unit, |e, path| {
            let depth = path.len().saturating_sub(1);
            moved.retain(|(d, _)| *d < depth);
            let classy = matches!(
                e.tag(),
                gimli::DW_TAG_structure_type
                    | gimli::DW_TAG_class_type
                    | gimli::DW_TAG_union_type
                    | gimli::DW_TAG_typedef
                    | gimli::DW_TAG_enumeration_type
            );
            if classy && e.attr_value(gimli::DW_AT_specification).is_some() {
                if let Some(q) = qualified_name(dwarf, &unit, e.offset()) {
                    let q = q.strip_prefix("::").map(str::to_string).unwrap_or(q);
                    moved.push((depth, q));
                }
            }
            // A nameless stub is named after its class for the scopes inside it only.
            if !is_named_type(e) || e.attr_value(gimli::DW_AT_name).is_none() {
                return true;
            }
            let name = match path.last() {
                Some((_, n)) if !n.is_empty() && name_head(n) == head => n.clone(),
                _ => return true,
            };
            let full = match moved.last() {
                Some((d, q)) if *d == depth => Some(q.clone()),
                Some((d, q)) => path_name(&path[d + 1..]).map(|rest| format!("{q}::{rest}")),
                None => path_name(path),
            };
            if scoped.is_some_and(|s| full.as_deref() != Some(s)) {
                return true;
            }
            go = visit(&name, full.as_deref(), &unit, e.offset());
            go
        });
        go
    };
    let mut units = dwarf.units();
    while let Some(header) = units.next()? {
        if !each(dwarf.unit(header)?) {
            return Ok(());
        }
    }
    let mut types = dwarf.type_units();
    while let Some(header) = types.next()? {
        if !each(dwarf.unit(header)?) {
            return Ok(());
        }
    }
    Ok(())
}

/// A struct, class, union or typedef DIE that can lead to a definition: not a bare
/// declaration (a type unit stub, with `DW_AT_signature`, is kept).
fn is_named_type(e: &gimli::DebuggingInformationEntry<Reader<'_>>) -> bool {
    matches!(
        e.tag(),
        gimli::DW_TAG_structure_type
            | gimli::DW_TAG_class_type
            | gimli::DW_TAG_union_type
            | gimli::DW_TAG_typedef
    ) && (e.attr_value(gimli::DW_AT_declaration).is_none()
        || e.attr_value(gimli::DW_AT_signature).is_some())
}

/// Each class definition (struct, class or union, not a declaration) whose
/// [`rtti_class_key`] is `key`, with its unit, in [`for_each_named_type`] order, until
/// `visit` returns `false`.
fn for_each_class_keyed<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    key: &str,
    visit: &mut dyn FnMut(
        &gimli::Unit<Reader<'a>>,
        &gimli::DebuggingInformationEntry<Reader<'a>>,
    ) -> bool,
) {
    let head = name_head(last_component(key));
    let _ = for_each_named_type(dwarf, &head, &mut |_, full, unit, at| {
        let Ok(e) = unit.entry(at) else {
            return true;
        };
        if !is_class_definition(&e) {
            return true;
        }
        match full {
            Some(p) if has_class_key(dwarf, unit, &e, p, key) => visit(unit, &e),
            _ => true,
        }
    });
}

/// The hash of a type name's head (before its first `<`, spaces dropped), by which
/// [`TypeNameIndex`] files its DIEs.
fn head_hash(name: &str) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for c in name.chars().take_while(|c| *c != '<') {
        if !c.is_whitespace() {
            h.write_u32(u32::from(c));
        }
    }
    h.finish()
}

/// A base type spelling with its words in one order, so gcc's and clang's spellings and
/// a C programmer's meet (`unsigned long`, `long unsigned int`, `unsigned long int`):
/// `int` beside another word and `signed` (but in `signed char`) are dropped, and the
/// rest sorted. A spelling with any other word is returned as written.
pub(crate) fn base_type_key(name: &str) -> String {
    const WORDS: [&str; 8] = [
        "int", "signed", "unsigned", "short", "long", "char", "double", "float",
    ];
    let mut words: Vec<&str> = name.split_whitespace().collect();
    if words.is_empty() || !words.iter().all(|w| WORDS.contains(w)) {
        return name.trim().to_string();
    }
    if !words.contains(&"char") {
        words.retain(|w| *w != "signed");
    }
    if words.len() > 1 {
        words.retain(|w| *w != "int");
    }
    if words.is_empty() {
        return "int".into();
    }
    words.sort_unstable();
    words.join(" ")
}

#[cfg(test)]
thread_local! {
    /// [`TypeNameIndex`] builds on this thread, so a test can tell a cached lookup.
    pub(crate) static NAME_INDEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// DIEs [`for_each_named_type_as`] read through the index on this thread (#913).
    pub(crate) static NAMED_TYPE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_name_index_build() {
    NAME_INDEX_BUILDS.with(|n| n.set(n.get() + 1));
}

/// One DIE a [`TypeNameIndex`] holds: its scope step, its unit (offset in `.debug_types`
/// when `in_types`, else `.debug_info`) and its offset there.
#[derive(Debug, Clone, Copy)]
struct NamedTypeAt {
    step: u32,
    in_types: bool,
    unit: usize,
    die: gimli::UnitOffset,
}

/// Every named struct, class, union and typedef DIE of one file that can lead to a
/// definition (see [`is_named_type`]), by the head of its name, with its scoped name
/// (#757): `type_layout` and the class lookups behind virtual base placement touch only
/// the DIEs a name may mean instead of walking every unit on each call.
struct TypeNameIndex {
    /// Scope steps, each `(parent, name)` once (as [`path_name`] spells a step; step 0 is
    /// the unit, with no name).
    steps: Vec<(u32, Box<str>)>,
    /// By [`head_hash`], in unit order: `.debug_info`, then `.debug_types`.
    by_head: HashMap<u64, Vec<NamedTypeAt>>,
    /// Every named struct, class, union, enumeration and typedef DIE, declarations
    /// included, in unit and DIE order (`.debug_info` first): the scoped name of a
    /// member's type by where it is.
    by_offset: Vec<NamedTypeAt>,
    /// The first base type of each spelling, by [`base_type_key`] (`print_value`, #445).
    bases: HashMap<Box<str>, NamedTypeAt>,
    /// Named enumeration definitions by [`head_hash`] (`print_value`).
    enums: HashMap<u64, Vec<NamedTypeAt>>,
    /// Variables with a location outside every function (globals, statics, namespace
    /// members), by name and by scoped name, in unit and DIE order (`print_value`).
    variables: HashMap<Box<str>, Vec<NamedTypeAt>>,
    variable_count: usize,
    /// `false` when the file has more than [`MAX_INDEXED_NAMED_TYPES`] (then unused).
    complete: bool,
    /// Each unit's abbreviations as read by an earlier lookup, by their offset in
    /// `.debug_abbrev`: a lookup reading many units parses each table once.
    abbreviations: Mutex<HashMap<usize, Arc<gimli::Abbreviations>>>,
}

/// Most DIEs one [`TypeNameIndex`] holds (24 bytes each, plus their names once).
const MAX_INDEXED_NAMED_TYPES: usize = 1 << 22;

static TYPE_NAME_INDEXES: FileCache<TypeNameIndex> = FileCache::new();

/// A [`TypeNameIndex`] of bytes read from a file that had not settled (#913), by their
/// identity: reused for [`UNSETTLED_INDEX_TTL`] after it was built, so lookups repeated
/// while the file settles (or forever, for a stamp in the future) do not each build one.
struct UnsettledIndex {
    file: DwarfFileId,
    built_at: std::time::Instant,
    /// Only a stamp in the future kept the file from settling (also when a later lookup
    /// found so and the read was past every other stamp's tick): once it settles the
    /// index is the kept one, whatever its age.
    only_future: bool,
    read_past_tick: bool,
    index: Arc<TypeNameIndex>,
}

static UNSETTLED_TYPE_NAMES: Mutex<Vec<UnsettledIndex>> = Mutex::new(Vec::new());
/// How long an index of unsettled bytes is reused. A write that keeps every stamp (the
/// same size, in the same clock tick) within it goes unseen for that long.
const UNSETTLED_INDEX_TTL: std::time::Duration = std::time::Duration::from_secs(5);
/// Most unsettled indexes kept at once; the oldest goes first.
const MAX_UNSETTLED_INDEXES: usize = 4;

/// Whether an unsettled index of `path` is held, so a test can tell an eviction.
#[cfg(test)]
fn unsettled_index_held(path: &str) -> bool {
    lock(&UNSETTLED_TYPE_NAMES)
        .iter()
        .any(|u| u.file.path == path)
}

/// The index of the unsettled bytes `unsettled`, built by `build` unless one built less
/// than [`UNSETTLED_INDEX_TTL`] ago is kept. An entry of a file that only a future stamp
/// keeps unsettled is kept past that, for [`promote_unsettled_type_names`].
fn unsettled_type_names(
    unsettled: &Unsettled,
    build: impl FnOnce() -> TypeNameIndex,
) -> Arc<TypeNameIndex> {
    let file = &unsettled.file;
    {
        let mut kept = lock(&UNSETTLED_TYPE_NAMES);
        let fresh = |u: &UnsettledIndex| u.built_at.elapsed() < UNSETTLED_INDEX_TTL;
        kept.retain(|u| fresh(u) || u.only_future);
        if let Some(u) = kept.iter_mut().find(|u| u.file == *file && fresh(u)) {
            // The other stamps have settled since; the bytes read are the same ones.
            u.only_future |= unsettled.only_future && u.read_past_tick;
            return u.index.clone();
        }
    }
    let index = Arc::new(build());
    let mut kept = lock(&UNSETTLED_TYPE_NAMES);
    kept.retain(|u| u.file.path != file.path);
    while kept.len() >= MAX_UNSETTLED_INDEXES {
        kept.remove(0);
    }
    kept.push(UnsettledIndex {
        file: file.clone(),
        built_at: std::time::Instant::now(),
        only_future: unsettled.only_future,
        read_past_tick: unsettled.read_past_tick,
        index: index.clone(),
    });
    index
}

/// The unsettled index of the now settled `file`, kept from here on, when only a stamp
/// in the future held it back, whatever its age: its identity is the settled one.
fn promote_unsettled_type_names(file: &DwarfFileId) -> Option<Arc<TypeNameIndex>> {
    let index = {
        let mut kept = lock(&UNSETTLED_TYPE_NAMES);
        let i = kept.iter().position(|u| u.file == *file && u.only_future)?;
        kept.remove(i).index
    };
    TYPE_NAME_INDEXES.adopt(file, index.clone());
    Some(index)
}

/// Files whose path ends so have a [`TypeNameIndex`] that takes this much longer to build, so a test can stand in
/// for a binary whose index takes seconds (#852), and the thread each build ran on.
#[cfg(test)]
pub(crate) static TEST_SLOW_INDEX: Mutex<Option<(String, std::time::Duration)>> = Mutex::new(None);
#[cfg(test)]
pub(crate) static TEST_INDEX_BUILT_ON: Mutex<Vec<(String, Option<String>)>> =
    Mutex::new(Vec::new());

/// Files whose path holds this have an unsettled [`TypeNameIndex`] that takes this much
/// longer to build (#913): a build slower than [`UNSETTLED_INDEX_TTL`].
#[cfg(test)]
pub(crate) static TEST_SLOW_UNSETTLED_INDEX: Mutex<Option<(String, std::time::Duration)>> =
    Mutex::new(None);

#[cfg(test)]
fn test_slow_unsettled_build(path: &str) {
    let delay = lock(&TEST_SLOW_UNSETTLED_INDEX)
        .as_ref()
        .filter(|(part, _)| path.contains(part.as_str()))
        .map(|(_, d)| *d);
    if let Some(d) = delay {
        std::thread::sleep(d);
    }
}

#[cfg(test)]
fn test_slow_index_build(path: &str) {
    let thread = std::thread::current().name().map(str::to_string);
    lock(&TEST_INDEX_BUILT_ON).push((path.to_string(), thread));
    let delay = lock(&TEST_SLOW_INDEX)
        .as_ref()
        .filter(|(suffix, _)| path.ends_with(suffix.as_str()))
        .map(|(_, d)| *d);
    if let Some(d) = delay {
        std::thread::sleep(d);
    }
}

impl TypeNameIndex {
    /// One walk over every unit.
    fn build(dwarf: &gimli::Dwarf<Reader<'_>>) -> Self {
        let mut index = Self {
            steps: vec![(0, "".into())],
            by_head: HashMap::new(),
            by_offset: Vec::new(),
            bases: HashMap::new(),
            enums: HashMap::new(),
            variables: HashMap::new(),
            variable_count: 0,
            complete: true,
            abbreviations: Mutex::new(HashMap::new()),
        };
        #[cfg(test)]
        note_name_index_build();
        let mut interned: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut intern = |steps: &mut Vec<(u32, Box<str>)>, parent: u32, name: &str| -> u32 {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (parent, name).hash(&mut h);
            let ids = interned.entry(h.finish()).or_default();
            if let Some(id) = ids
                .iter()
                .find(|&&id| steps[id as usize].0 == parent && &*steps[id as usize].1 == name)
            {
                return *id;
            }
            let id = u32::try_from(steps.len()).unwrap_or(u32::MAX);
            steps.push((parent, name.into()));
            ids.push(id);
            id
        };
        let mut count = 0usize;
        // Each type unit's type's name by its signature, and the steps of the nameless
        // stubs that stand for one, by signature.
        let mut signed_names: HashMap<u64, String> = HashMap::new();
        let mut stubs: HashMap<u32, u64> = HashMap::new();
        let mut headers = dwarf.units();
        let mut type_headers = dwarf.type_units();
        loop {
            let (header, in_types) = match headers.next() {
                Ok(Some(h)) => (h, false),
                _ => match type_headers.next() {
                    Ok(Some(h)) => (h, true),
                    _ => break,
                },
            };
            let unit_at = header.offset().0;
            let signed = type_signature(&header);
            let Ok(unit) = dwarf.unit(header) else {
                continue;
            };
            // The step of each class or enumeration declaration, for a definition
            // elsewhere in the unit that names it by `DW_AT_specification` (gcc's DWARF 4
            // type units define a class or enumeration outside its namespace).
            let mut declared: HashMap<gimli::UnitOffset, u32> = HashMap::new();
            let mut scopes: Vec<u32> = Vec::new();
            // Whether each scope is inside a function (its variables are locals).
            let mut in_code: Vec<bool> = Vec::new();
            let mut entries = unit.entries();
            while let Ok(Some(e)) = entries.next_dfs() {
                let Ok(d) = usize::try_from(e.depth()) else {
                    continue;
                };
                scopes.truncate(d);
                in_code.truncate(d);
                let parent = scopes.last().copied().unwrap_or(0);
                let code = in_code.last().copied().unwrap_or(false);
                if matches!(
                    e.tag(),
                    gimli::DW_TAG_compile_unit
                        | gimli::DW_TAG_type_unit
                        | gimli::DW_TAG_partial_unit
                ) {
                    scopes.push(0);
                    in_code.push(false);
                    continue;
                }
                in_code.push(
                    code || matches!(
                        e.tag(),
                        gimli::DW_TAG_subprogram
                            | gimli::DW_TAG_lexical_block
                            | gimli::DW_TAG_inlined_subroutine
                    ),
                );
                if !in_types && !code && !index.add_value_name(dwarf, &unit, unit_at, e, parent) {
                    index.give_up();
                    return index;
                }
                let classy = matches!(
                    e.tag(),
                    gimli::DW_TAG_structure_type
                        | gimli::DW_TAG_class_type
                        | gimli::DW_TAG_union_type
                        | gimli::DW_TAG_typedef
                );
                let enumeration = e.tag() == gimli::DW_TAG_enumeration_type;
                let mut step = parent;
                if classy || enumeration || e.has_children() {
                    let name = e
                        .attr_value(gimli::DW_AT_name)
                        .and_then(|v| dwarf.attr_string(&unit, v).ok())
                        .map(|s| s.to_string_lossy())
                        .unwrap_or_default();
                    let typed = signed.filter(|(_, at)| *at == e.offset());
                    if let Some((sig, _)) = typed.filter(|_| !name.is_empty()) {
                        signed_names.insert(sig.0, name.to_string());
                    }
                    // A nameless stub of a class in a type unit (clang's type units nest
                    // a class's members in such a stub of the class around them) is
                    // named as the class it stands for, once every unit is read.
                    let stub = match e.attr_value(gimli::DW_AT_signature) {
                        Some(gimli::AttributeValue::DebugTypesRef(sig))
                            if name.is_empty() && (classy || enumeration) =>
                        {
                            Some(sig.0)
                        }
                        _ => None,
                    };
                    let placeholder;
                    let spelled = match (e.tag(), name.is_empty(), stub) {
                        (_, _, Some(sig)) => {
                            placeholder = format!("\0{sig:x}");
                            &*placeholder
                        }
                        (gimli::DW_TAG_namespace, true, _) => "(anonymous namespace)",
                        _ => &*name,
                    };
                    let spec = e
                        .attr_value(gimli::DW_AT_specification)
                        .filter(|_| classy || enumeration);
                    step = match spec {
                        None => intern(&mut index.steps, parent, spelled),
                        Some(gimli::AttributeValue::UnitRef(o)) if declared.contains_key(&o) => {
                            declared[&o]
                        }
                        Some(_) => match qualified_name(dwarf, &unit, e.offset()) {
                            Some(q) => intern(&mut index.steps, 0, q.trim_start_matches("::")),
                            None => intern(&mut index.steps, parent, spelled),
                        },
                    };
                    if let Some(sig) = stub {
                        stubs.insert(step, sig);
                    }
                    if (classy || enumeration) && e.attr_value(gimli::DW_AT_declaration).is_some() {
                        declared.insert(e.offset(), step);
                    }
                    if (classy || enumeration) && !name.is_empty() {
                        count += 1;
                        if count > MAX_INDEXED_NAMED_TYPES {
                            index.give_up();
                            return index;
                        }
                        let at = NamedTypeAt {
                            step,
                            in_types,
                            unit: unit_at,
                            die: e.offset(),
                        };
                        index.by_offset.push(at);
                        if classy && is_named_type(e) {
                            index.by_head.entry(head_hash(&name)).or_default().push(at);
                        }
                        if enumeration && e.attr_value(gimli::DW_AT_declaration).is_none() {
                            index.enums.entry(head_hash(&name)).or_default().push(at);
                        }
                    }
                }
                scopes.push(step);
            }
        }
        for (step, sig) in stubs {
            let name = signed_names
                .get(&sig)
                .cloned()
                .unwrap_or_else(|| unresolved_stub_name(sig));
            if let Some(s) = index.steps.get_mut(step as usize) {
                s.1 = name.into();
            }
        }
        index
    }

    /// Too many DIEs to index: nothing is kept, and lookups walk the units.
    fn give_up(&mut self) {
        self.complete = false;
        self.by_head.clear();
        self.by_offset.clear();
        self.bases.clear();
        self.enums.clear();
        self.variables.clear();
    }

    /// Adds `e` of `.debug_info` (outside every function, under the scope `parent`) when
    /// it is a base type or a variable with a location; `false` once the index is full.
    fn add_value_name<'a>(
        &mut self,
        dwarf: &gimli::Dwarf<Reader<'a>>,
        unit: &gimli::Unit<Reader<'a>>,
        unit_at: usize,
        e: &gimli::DebuggingInformationEntry<Reader<'a>>,
        parent: u32,
    ) -> bool {
        let at = NamedTypeAt {
            step: parent,
            in_types: false,
            unit: unit_at,
            die: e.offset(),
        };
        match e.tag() {
            gimli::DW_TAG_base_type => {
                if let Some(name) = die_name(dwarf, unit, e) {
                    self.bases.entry(base_type_key(&name).into()).or_insert(at);
                }
            }
            gimli::DW_TAG_variable if e.attr_value(gimli::DW_AT_location).is_some() => {
                // A definition of a declared variable (a C++ static member, a namespace
                // member defined outside it) is named on the declaration.
                let declared = match e.attr_value(gimli::DW_AT_specification) {
                    Some(gimli::AttributeValue::UnitRef(o)) => Some(o),
                    _ => None,
                };
                let own = die_name(dwarf, unit, e);
                let name = own.or_else(|| {
                    let d = unit.entry(declared?).ok()?;
                    die_name(dwarf, unit, &d)
                });
                let Some(name) = name else {
                    return true;
                };
                let scoped = match declared {
                    Some(o) => qualified_name(dwarf, unit, o)
                        .map(|q| q.trim_start_matches("::").to_string()),
                    None => self.full_name(parent).map(|p| format!("{p}::{name}")),
                };
                self.variable_count += 1;
                if self.variable_count > MAX_INDEXED_NAMED_TYPES {
                    return false;
                }
                if let Some(q) = scoped.filter(|q| *q != name) {
                    self.variables.entry(q.into()).or_default().push(at);
                }
                self.variables.entry(name.into()).or_default().push(at);
            }
            _ => {}
        }
        true
    }

    /// The unit at `offset` of `.debug_types` (`in_types`) or `.debug_info`, its
    /// abbreviations parsed once per file.
    fn unit_at<'a>(
        &self,
        dwarf: &gimli::Dwarf<Reader<'a>>,
        in_types: bool,
        offset: usize,
    ) -> Option<gimli::Unit<Reader<'a>>> {
        let header = unit_header_at(dwarf, in_types, offset)?;
        let at = header.debug_abbrev_offset().0;
        let kept = lock(&self.abbreviations).get(&at).cloned();
        let abbreviations = match kept {
            Some(a) => a,
            None => {
                let a = dwarf.abbreviations(&header).ok()?;
                lock(&self.abbreviations).insert(at, a.clone());
                a
            }
        };
        gimli::Unit::new_with_abbreviations(dwarf, header, abbreviations).ok()
    }

    /// The scoped name of the named type DIE at `die` of the unit at `unit`, when the
    /// index holds it (`None` too for an anonymous one).
    fn scoped_at(&self, in_types: bool, unit: usize, die: gimli::UnitOffset) -> Option<String> {
        let key = (in_types, unit, die.0);
        let i = self
            .by_offset
            .binary_search_by(|a| (a.in_types, a.unit, a.die.0).cmp(&key))
            .ok()?;
        self.full_name(self.by_offset[i].step)
    }

    /// The DIEs whose name has the head `head`.
    fn named(&self, head: &str) -> &[NamedTypeAt] {
        self.by_head
            .get(&head_hash(head))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The scoped name of `step`, as [`path_name`] spells it; `None` when its last step
    /// has no name.
    fn full_name(&self, step: u32) -> Option<String> {
        let mut names: Vec<&str> = Vec::new();
        let mut at = step;
        while at != 0 && names.len() < 4096 {
            let (parent, name) = self.steps.get(at as usize)?;
            names.push(name);
            at = *parent;
        }
        names.first().filter(|n| !n.is_empty())?;
        names.reverse();
        Some(names.join("::"))
    }
}

/// Where a `type_layout` name leads once typedefs and type unit stubs are followed (a few
/// hops, into other units and type units): the unit when not `unit`, and the DIE offset.
fn layout_target<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
) -> (Option<gimli::Unit<Reader<'a>>>, gimli::UnitOffset) {
    let mut held: Option<gimli::Unit<Reader<'a>>> = None;
    let mut at = offset;
    for _ in 0..8 {
        let u = held.as_ref().unwrap_or(unit);
        let next = match signature_target(dwarf, u, at) {
            Some((tu, to)) => Some((Some(tu), to)),
            None => match u.entry(at) {
                Ok(die) if die.tag() == gimli::DW_TAG_typedef => die
                    .attr_value(gimli::DW_AT_type)
                    .and_then(|v| resolve_ref(dwarf, u, v)),
                _ => None,
            },
        };
        match next {
            Some((Some(other), to)) => (held, at) = (Some(other), to),
            Some((None, to)) => at = to,
            None => break,
        }
    }
    (held, at)
}

type Reader<'a> = gimli::EndianSlice<'a, gimli::RunTimeEndian>;

pub mod debug_file;
pub mod dwarf_types;

use debug_file::{DebugLookup, DebugSource};

/// `DW_AT_data_member_location` of `m` in bytes: a constant, or the block holding a lone
/// `DW_OP_plus_uconst N` that gcc and clang write at DWARF 2 (#638); any other expression
/// is unknown (`None`). Without a location, a member that is not a bitfield but has a
/// `DW_AT_data_bit_offset` is at that many bits' byte (`None` when it is not a whole
/// byte, #673); any other member, in a struct or a union, bitfield or not, is at 0: DWARF
/// 4 5.5.6 and DWARF 5 5.7.6 say a member at the start of its container needs neither a
/// location nor a bit offset. A bitfield's `DW_AT_data_bit_offset` places its bits from
/// there, and an older `DW_AT_bit_offset` counts within a storage unit at 0 (#673).
fn member_location(
    m: &gimli::DebuggingInformationEntry<Reader<'_>>,
    encoding: gimli::Encoding,
) -> Option<u64> {
    let Some(attr) = m.attr(gimli::DW_AT_data_member_location) else {
        if m.attr(gimli::DW_AT_bit_size).is_some() {
            return Some(0);
        }
        return match m.attr_value(gimli::DW_AT_data_bit_offset) {
            None => Some(0),
            Some(v) => v
                .udata_value()
                .filter(|bits| bits % 8 == 0)
                .map(|bits| bits / 8),
        };
    };
    match attr.value() {
        gimli::AttributeValue::Exprloc(expr) => lone_plus_uconst(expr.0, encoding),
        gimli::AttributeValue::Block(block) => lone_plus_uconst(block, encoding),
        v => v.udata_value(),
    }
}

/// `N` when `ops` is exactly `DW_OP_plus_uconst N`.
fn lone_plus_uconst(mut ops: Reader<'_>, encoding: gimli::Encoding) -> Option<u64> {
    match gimli::Operation::parse(&mut ops, encoding).ok()? {
        gimli::Operation::PlusConstant { value } if ops.is_empty() => Some(value),
        _ => None,
    }
}

/// The bit offset of a `bits`-wide bitfield member from the start of its struct (#633),
/// in DWARF's bit order: from the least significant bit of each byte on a little-endian
/// target, from the most significant on a big-endian one (DWARF 5 D.2.8). Byte `n / 8`
/// holds bit `n` either way (#662). `DW_AT_data_bit_offset` (DWARF 5 gcc) is that count.
/// The DWARF 2/3 `DW_AT_bit_offset` that gcc's DWARF 4 and clang (tuned for gdb) still
/// write counts from the most significant bit of a storage unit of `DW_AT_byte_size`
/// bytes (else the member type's `type_size`) at `location`: the field starts
/// `bit_offset` bits into the unit on a big-endian target, and
/// `storage bits - bit_offset - bits` above it on a little-endian one. That is negative
/// for a field straddling the unit's end (packed structs), which still gives the right
/// position. `None` when the unit's `location` is unknown.
fn data_bit_offset(
    m: &gimli::DebuggingInformationEntry<Reader<'_>>,
    little_endian: bool,
    location: Option<u64>,
    type_size: Option<u64>,
    bits: u64,
) -> Option<u64> {
    if let Some(at) = m
        .attr_value(gimli::DW_AT_data_bit_offset)
        .and_then(|v| v.udata_value())
    {
        return Some(at);
    }
    let storage = m
        .attr_value(gimli::DW_AT_byte_size)
        .and_then(|v| v.udata_value())
        .or(type_size)?;
    // clang writes a negative offset in a fixed-size form (`DW_FORM_data8`, 2^64 - 16);
    // a value past the storage unit can only be one, so it is read as signed at the
    // form's width (the raw form: gimli's `value` widens it to `Udata`).
    use gimli::AttributeValue as A;
    let from_msb = match m.attr(gimli::DW_AT_bit_offset)?.raw_value() {
        A::Sdata(v) => v,
        A::Udata(v) => i64::try_from(v).ok()?,
        v if v.udata_value()? < storage.saturating_mul(8) => {
            i64::try_from(v.udata_value()?).ok()?
        }
        A::Data1(v) => i64::from(v as i8),
        A::Data2(v) => i64::from(v as i16),
        A::Data4(v) => i64::from(v as i32),
        A::Data8(v) => v as i64,
        _ => return None,
    };
    let unit = i128::from(location?) * 8;
    let at = if little_endian {
        unit + i128::from(storage) * 8 - i128::from(from_msb) - i128::from(bits)
    } else {
        unit + i128::from(from_msb)
    };
    u64::try_from(at).ok()
}

/// Most [`collect_members`] calls nested on one thread (#741): the levels of a requested
/// layout or field path, and inside them each extents walk a virtual base's placement
/// makes ([`class_extents_named`]), all on the tracer thread's stack. Past it the layout
/// is refused, never measured in part, and the stack cannot overflow (see
/// `crate::tracer`, whose thread has room for this many).
const MAX_LAYOUT_NESTING: usize = 1024;

thread_local! {
    static LAYOUT_NESTING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One level of [`collect_members`] nesting, counted while it lives.
struct Nesting;

impl Nesting {
    fn enter() -> Result<Nesting> {
        LAYOUT_NESTING.with(|n| {
            if n.get() >= MAX_LAYOUT_NESTING {
                bail!("the layout nests more than {MAX_LAYOUT_NESTING} levels deep");
            }
            n.set(n.get() + 1);
            Ok(Nesting)
        })
    }
}

impl Drop for Nesting {
    fn drop(&mut self) {
        LAYOUT_NESTING.with(|n| n.set(n.get().saturating_sub(1)));
    }
}

/// Members of the struct/union at `offset`, named `prefix` + name and placed `base` bytes
/// into the outermost struct (`None`: unknown); nested aggregates are expanded `depth` more levels. Member
/// types are followed into other units and type units (`DW_FORM_ref_sig8`, gcc's DWARF 4
/// with -fdebug-types-section). With `live`, virtual bases are placed from the object's
/// vtable, checked against `anchor`, the complete object holding these members.
#[allow(clippy::too_many_arguments)]
fn collect_members<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    prefix: &str,
    base: Option<u64>,
    depth: usize,
    live: Option<&Live<'_>>,
    anchor: &Anchor,
    out: &mut Vec<Member>,
) -> Result<()> {
    use gimli::{Reader as _, Section as _};
    let _nesting = Nesting::enter()?;
    let little_endian = dwarf.debug_info.reader().endian() == gimli::RunTimeEndian::Little;
    let mut kids = Vec::new();
    {
        let mut tree = unit.entries_tree(Some(offset))?;
        let root = tree.root()?;
        let mut children = root.children();
        while let Some(child) = children.next()? {
            kids.push(child.entry().offset());
        }
    }
    // How many members and bases of this aggregate take each name, so a base whose
    // unqualified name another one takes is named by its qualified name instead (#698).
    let mut taken: HashMap<String, usize> = HashMap::new();
    count_names(dwarf, unit, &kids, 0, &mut taken)?;
    for k in kids {
        let m = &unit.entry(k)?;
        // A C++ static data member (DWARF 4 writes it as a declared member) has no place
        // in the layout. A base class (`DW_TAG_inheritance`) is a subobject named by its
        // class (#698); a virtual one has no fixed offset: gcc and clang place it with a
        // location expression that reads the vtable.
        let base_kind = match m.tag() {
            gimli::DW_TAG_member if m.attr_value(gimli::DW_AT_declaration).is_none() => None,
            gimli::DW_TAG_inheritance => Some(match m.attr_value(gimli::DW_AT_virtuality) {
                None => BaseKind::Direct,
                Some(gimli::AttributeValue::Virtuality(v)) if v == gimli::DW_VIRTUALITY_none => {
                    BaseKind::Direct
                }
                Some(v) if v.udata_value() == Some(0) => BaseKind::Direct,
                Some(_) => BaseKind::Virtual,
            }),
            _ => continue,
        };
        let location = match base_kind {
            Some(BaseKind::Virtual) => None,
            _ => member_location(m, unit.encoding()),
        };
        let type_ref = m
            .attr_value(gimli::DW_AT_type)
            .and_then(|v| resolve_ref(dwarf, unit, v));
        let (type_name, msize, kind) = match &type_ref {
            Some((other, o)) => {
                let u = other.as_ref().unwrap_or(unit);
                let (n, s) = describe_type(dwarf, u, *o, 0);
                (n, s, scalar_kind(dwarf, u, *o, 0))
            }
            None => ("?".to_string(), None, None),
        };
        let bit_size = m
            .attr_value(gimli::DW_AT_bit_size)
            .and_then(|v| v.udata_value());
        let bit_offset =
            bit_size.and_then(|bits| data_bit_offset(m, little_endian, location, msize, bits));
        // A bitfield sits at the byte holding its first bit, whichever DWARF placed it;
        // when that bit cannot be placed, at its storage unit's location.
        let rel = bit_offset.map(|b| b / 8).or(location);
        let at = match base_kind {
            // A virtual base of a live object: where its vtable says, from the subobject
            // whose class names it (#709), once the vtable is shown to describe an object
            // of that class that holds the whole base.
            Some(BaseKind::Virtual) => {
                base.zip(live)
                    .zip(vbase_slot(m, unit.encoding()))
                    .and_then(|((b, live), slot)| {
                        let facts = (live.read)(b, slot, unit.encoding().address_size)?;
                        // The virtual base's own class, whose name must be unique too.
                        let class = type_ref.as_ref().and_then(|(other, o)| {
                            let u = other.as_ref().unwrap_or(unit);
                            let (further, at) = aggregate_of(dwarf, u, *o, 0)?;
                            live.class_key_at(dwarf, further.as_ref().unwrap_or(u), at)
                        })?;
                        let placing = Placing {
                            obj: b,
                            size: msize?,
                            class: &class,
                            anchor,
                        };
                        place_virtual_base(dwarf, unit, offset, &placing, &facts, live)
                    })
            }
            _ => base.zip(rel).map(|(b, r)| b + r),
        };
        let nested = type_ref
            .filter(|_| bit_size.is_none())
            .and_then(|(other, o)| match other {
                None => aggregate_of(dwarf, unit, o, 0),
                Some(other) => aggregate_of(dwarf, &other, o, 0)
                    .map(|(further, at)| (Some(further.unwrap_or(other)), at)),
            });
        let nested = nested
            .as_ref()
            .map(|(other, at)| (other.as_ref().unwrap_or(unit), *at));
        let own = match base_kind {
            Some(_) => base_name(dwarf, unit, nested, &type_name, false),
            None => die_name(dwarf, unit, m),
        };
        // An anonymous struct/union: C reads its fields as the outer struct's own.
        if own.is_none() {
            if let Some((u, inner)) = nested {
                collect_members(dwarf, u, inner, prefix, at, depth, live, anchor, out)?;
                continue;
            }
        }
        // A base whose name a sibling member or base also takes (`struct TwoB : n1::B,
        // n2::B`, `struct S : A { int A; }`) is named with its scopes: `n1::B`, `::A`.
        let own = match (base_kind, own) {
            (Some(_), Some(n)) if taken.get(&n).is_some_and(|&c| c > 1) => {
                base_name(dwarf, unit, nested, &type_name, true).or(Some(n))
            }
            (_, own) => own,
        };
        let name = format!("{prefix}{}", own.as_deref().unwrap_or("<anon>"));
        let dsize = nested
            .filter(|_| base_kind.is_none())
            .and_then(|(u, at)| class_dsize(dwarf, u, at, 0));
        out.push(Member {
            name: name.clone(),
            offset: at,
            size: msize,
            type_name,
            bit_size,
            bit_offset: bit_offset.zip(base).map(|(b, base)| b + base * 8),
            kind,
            base: base_kind,
            dsize,
        });
        if let (Some((u, inner)), true) = (nested, depth > 0) {
            let prefix = format!("{name}.");
            // A base is part of the same complete object; a data member of class type is
            // a complete object of its own.
            let own_anchor;
            let anchor = match base_kind {
                Some(_) => anchor,
                None => {
                    own_anchor = Anchor::new(dwarf, u, inner, at, msize, live, true);
                    &own_anchor
                }
            };
            collect_members(dwarf, u, inner, &prefix, at, depth - 1, live, anchor, out)?;
        }
    }
    Ok(())
}

/// Counts into `taken` the names that the member and base DIEs `kids` give in
/// `type_layout`: a member's own name, a base's unqualified class name, and the names of
/// an anonymous struct/union member's fields, which C reads as the outer struct's own.
fn count_names<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    kids: &[gimli::UnitOffset],
    hops: usize,
    taken: &mut HashMap<String, usize>,
) -> Result<()> {
    for &k in kids {
        let m = unit.entry(k)?;
        let type_ref = m
            .attr_value(gimli::DW_AT_type)
            .and_then(|v| resolve_ref(dwarf, unit, v));
        let name = match m.tag() {
            gimli::DW_TAG_member if m.attr_value(gimli::DW_AT_declaration).is_none() => {
                die_name(dwarf, unit, &m)
            }
            gimli::DW_TAG_inheritance => Some(match &type_ref {
                Some((other, o)) => {
                    let u = other.as_ref().unwrap_or(unit);
                    let class = aggregate_of(dwarf, u, *o, 0);
                    let class = class
                        .as_ref()
                        .map(|(further, at)| (further.as_ref().unwrap_or(u), *at));
                    let ty = describe_type(dwarf, u, *o, 0).0;
                    base_name(dwarf, unit, class, &ty, false).unwrap_or(ty)
                }
                None => "?".to_string(),
            }),
            _ => continue,
        };
        if let Some(name) = name {
            *taken.entry(name).or_default() += 1;
            continue;
        }
        // An anonymous member: its aggregate's fields, a few levels deep.
        let inner = type_ref
            .filter(|_| hops < 8)
            .and_then(|(other, o)| match other {
                None => aggregate_of(dwarf, unit, o, 0),
                Some(other) => aggregate_of(dwarf, &other, o, 0)
                    .map(|(further, at)| (Some(further.unwrap_or(other)), at)),
            });
        if let Some((other, at)) = inner {
            let u = other.as_ref().unwrap_or(unit);
            let mut grand = Vec::new();
            let mut tree = u.entries_tree(Some(at))?;
            let root = tree.root()?;
            let mut children = root.children();
            while let Some(child) = children.next()? {
                grand.push(child.entry().offset());
            }
            count_names(dwarf, u, &grand, hops + 1, taken)?;
        }
    }
    Ok(())
}

/// A base class's member name from its type's: `Base`, not the C-style `struct Base`.
fn unqualified_base(type_name: &str) -> String {
    type_name
        .strip_prefix("struct ")
        .unwrap_or(type_name)
        .to_string()
}

/// A base class's member name in `type_layout`: unqualified (`B`), or with `scoped` its
/// name with its scopes (`n1::B`, `::A`; `None` when they cannot be told), for a base
/// whose unqualified name is taken twice. `class` is the base's class DIE, `unit` the unit
/// of the class inheriting it. A class with no name of its own (`typedef struct { int q; }
/// T;`, #709) is named after its typedef, `T` and `n1::T`; one without even that keeps
/// `<anon>`, scoped as `n1::<anon>`, and in an anonymous namespace always scoped,
/// `(anonymous namespace)::<anon>` (#718).
fn base_name<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    class: Option<(&gimli::Unit<Reader<'a>>, gimli::UnitOffset)>,
    type_name: &str,
    scoped: bool,
) -> Option<String> {
    let plain = unqualified_base(type_name);
    let Some((u, at)) = class else {
        return (!scoped).then_some(plain);
    };
    let nameless = u
        .entry(at)
        .ok()
        .is_some_and(|die| die.attr_value(gimli::DW_AT_name).is_none());
    if !nameless {
        return match scoped {
            false => Some(plain),
            true => qualified_name(dwarf, u, at),
        };
    }
    if let Some(name) = typedef_name_of(dwarf, unit, u, at) {
        return Some(match (scoped, name.rsplit_once("::")) {
            (false, Some((_, last))) => last.to_string(),
            (false, None) | (true, Some(_)) => name,
            (true, None) => format!("::{name}"),
        });
    }
    let path = scoped_path(dwarf, u, at);
    // In an anonymous namespace even the unqualified name keeps its scopes (#718): there
    // gcc writes `<anon>` as the class's linkage name and no typedef that nothing but
    // base specifiers use, so the scope is all that tells it from an unnamed class
    // anywhere else. gcc's type units (`-fdebug-types-section`)
    // leave out the anonymous namespace around such a class; its `<anon>` linkage name,
    // which gcc gives a nameless class with internal linkage, stands for it.
    let in_anonymous = path.as_deref().is_some_and(|path| {
        path.iter()
            .any(|(t, n)| *t == gimli::DW_TAG_namespace && n.is_empty())
    });
    let internal = u.entry(at).ok().is_some_and(|die| {
        die.attr_value(gimli::DW_AT_linkage_name)
            .and_then(|v| dwarf.attr_string(u, v).ok())
            .is_some_and(|s| s.slice() == b"<anon>")
    });
    if !scoped && !in_anonymous && !internal {
        return Some(plain);
    }
    path.map(|path| {
        let mut steps: Vec<String> = path
            .iter()
            .filter(|(t, _)| *t != gimli::DW_TAG_compile_unit)
            .map(|(t, n)| match (*t, n.is_empty()) {
                (gimli::DW_TAG_namespace, true) => "(anonymous namespace)".to_string(),
                _ => n.clone(),
            })
            .collect();
        if internal && !in_anonymous {
            steps.insert(0, "(anonymous namespace)".to_string());
        }
        match steps.split_last() {
            Some((_, [])) | None => "::<anon>".to_string(),
            Some((_, outer)) => format!("{}::<anon>", outer.join("::")),
        }
    })
    .or((!scoped).then_some(plain))
}

/// The scoped typedef name (`n1::T`) of the nameless class DIE at `at` in `u`, for a class
/// named only by a typedef for linkage purposes. gcc gives the class the mangled name as
/// `DW_AT_linkage_name` (`N2n11TE`) and no typedef DIE. clang gives it neither name and
/// writes the typedef only when a variable or member uses it; that typedef is looked for
/// in the class's unit, in `near` (the unit using the class as a base) and, for a class
/// in a type unit, in every compile unit.
fn typedef_name_of<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    near: &gimli::Unit<Reader<'a>>,
    u: &gimli::Unit<Reader<'a>>,
    at: gimli::UnitOffset,
) -> Option<String> {
    let die = u.entry(at).ok()?;
    let linkage = die
        .attr_value(gimli::DW_AT_linkage_name)
        .or_else(|| die.attr_value(gimli::DW_AT_MIPS_linkage_name))
        .and_then(|v| dwarf.attr_string(u, v).ok())
        .map(|s| s.to_string_lossy().into_owned());
    if let Some(name) = linkage.and_then(|raw| {
        let mangled = format!("_Z{raw}");
        cpp_demangle::Symbol::new(mangled.as_bytes())
            .ok()?
            .demangle()
            .ok()
    }) {
        return Some(name);
    }
    let target = (u.header.offset(), at);
    let named_in = |unit: &gimli::Unit<Reader<'a>>| {
        let mut found = None;
        let mut entries = unit.entries();
        while let Ok(Some(e)) = entries.next_dfs() {
            if e.tag() != gimli::DW_TAG_typedef {
                continue;
            }
            let Some((other, o)) = e
                .attr_value(gimli::DW_AT_type)
                .and_then(|v| resolve_ref(dwarf, unit, v))
            else {
                continue;
            };
            let to = other.as_ref().unwrap_or(unit);
            // A stub standing for a type unit's class.
            let lands = match signature_target(dwarf, to, o) {
                Some((tu, to)) => (tu.header.offset(), to),
                None => (to.header.offset(), o),
            };
            if lands == target {
                found = Some(e.offset());
                break;
            }
        }
        let name = qualified_name(dwarf, unit, found?)?;
        Some(name.strip_prefix("::").unwrap_or(&name).to_string())
    };
    if let Some(name) = named_in(u).or_else(|| named_in(near)) {
        return Some(name);
    }
    // A class in a type unit (clang's -fdebug-types-section) is shared, so its typedef
    // may be in any compile unit; outside one, another unit's typedef names its own copy.
    if !matches!(
        u.header.type_(),
        gimli::UnitType::Type { .. } | gimli::UnitType::SplitType { .. }
    ) {
        return None;
    }
    let seen = [u.header.offset(), near.header.offset()];
    let mut headers = dwarf.units();
    while let Ok(Some(h)) = headers.next() {
        if seen.contains(&h.offset()) {
            continue;
        }
        if let Some(name) = dwarf.unit(h).ok().as_ref().and_then(named_in) {
            return Some(name);
        }
    }
    None
}

/// The complete object that members' virtual bases are checked against (#718): the
/// requested type, or a data member of class type inside it. Its scoped name (as a
/// demangled RTTI name spells it, looked up only for a live object), its offset from the
/// outermost object and its DWARF size. A data member is `exact`: always a complete
/// object of its declared class, never a base of a more derived one.
struct Anchor {
    name: Option<String>,
    at: Option<u64>,
    size: Option<u64>,
    exact: bool,
}

impl Anchor {
    fn new<'a>(
        dwarf: &gimli::Dwarf<Reader<'a>>,
        unit: &gimli::Unit<Reader<'a>>,
        class: gimli::UnitOffset,
        at: Option<u64>,
        size: Option<u64>,
        live: Option<&Live<'_>>,
        exact: bool,
    ) -> Self {
        let name = live.and_then(|live| live.class_key_at(dwarf, unit, class));
        Anchor {
            name,
            at,
            size,
            exact,
        }
    }
}

/// A virtual base being placed: the offset (from the outermost object) of the subobject
/// whose class names it, the base's size and scoped class name, and the complete object
/// holding them.
struct Placing<'p> {
    obj: u64,
    size: u64,
    class: &'p str,
    anchor: &'p Anchor,
}

/// The offset from the outermost object of a virtual base of the class at `class` (in
/// `unit`), whose subobject sits `placing.obj` bytes in, from what its vtable says
/// (#709). Only when the vtable describes an object holding a subobject of that class
/// exactly where the vptr is (#718): the RTTI's class, or one of its bases offset-to-top
/// bytes into it; and when that object holds the anchor (the requested type, or the data
/// member of class type the subobject is in) where its DWARF layout puts it: the anchor's
/// class is the object's class or one of its bases at the offset that the subobject's
/// own DWARF offset in the anchor gives, or for a construction vtable the complete object
/// being built, at its start. A data member anchor must be the object itself (its class
/// the RTTI's, or the complete one being built, at offset 0). That object (from offset-to-top, or for a construction
/// vtable the complete object being built around it) must hold the anchor and all
/// `placing.size` bytes of the base, measured with its class's DWARF size. `None`
/// otherwise.
fn place_virtual_base<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    class: gimli::UnitOffset,
    placing: &Placing<'_>,
    facts: &VtableFacts,
    live: &Live<'_>,
) -> Option<u64> {
    // Names are compared in one spelling, as RTTI names are read (#718), constant
    // template arguments with their type (#757).
    let own = live.class_key_at(dwarf, unit, class)?;
    let own = own.as_str();
    // The vptr must be the address point of a subobject of this very class (#718): one
    // offset-to-top bytes into the object the vtable describes. A vptr shared by another
    // subobject (`L` asked for at the `A` that starts `struct X : A, L`) holds that
    // subobject's virtual base offsets, not this class's.
    let here = u64::try_from(facts.offset_to_top.checked_neg()?).ok()?;
    // The list's checks, made once for all the object's virtual bases (#741).
    let key = Arc::as_ptr(&facts.subobjects) as usize;
    let listed = |class: &str, at: u64| {
        let mut objects = live.objects.borrow_mut();
        let checks = objects.entry(key).or_insert_with(|| ObjectChecks {
            _list: facts.subobjects.clone(),
            at: facts
                .subobjects
                .iter()
                .map(|s| (s.class.clone(), s.at))
                .collect(),
            places: HashMap::new(),
        });
        checks.at.contains(&(class.to_string(), at))
    };
    if !listed(own, here) {
        return None;
    }
    // The anchor must sit in that object where DWARF puts the subobject in the anchor: a
    // vptr copied from elsewhere in the object (`L2`'s vptr set to `Y`'s primary one)
    // agrees with itself but not with the layout of the requested type.
    let anchor = placing.anchor;
    let (Some(name), Some(anchor_at), Some(anchor_size)) =
        (anchor.name.as_deref(), anchor.at, anchor.size)
    else {
        return None;
    };
    let obj = i128::from(placing.obj);
    let begin = i128::from(here) - (obj - i128::from(anchor_at));
    let built = matches!(&facts.construction,
        Some((complete, before)) if complete == name && begin == -i128::from(*before));
    // A data member is a complete object of its class: a vtable of a class derived from it
    // (a `W : Y` vptr copied into a `Y` member) would place bases past the member.
    let anchored = built
        || match (anchor.exact, &facts.construction) {
            (true, Some(_)) => false,
            (true, None) => begin == 0 && facts.subobjects.first().is_some_and(|s| s.class == name),
            (false, _) => u64::try_from(begin).is_ok_and(|begin| listed(name, begin)),
        };
    if !anchored {
        return None;
    }
    let (whole, before) = match &facts.construction {
        None => (&facts.subobjects.first()?.class, 0),
        Some((complete, at)) => (complete, *at),
    };
    // Classes are told apart by name, so every class the checks rely on (the virtual
    // base's own class too) must have one name program-wide (#718): not in an anonymous
    // namespace, where each translation
    // unit has its own class of that name (another unit's vtable would pass for this
    // one's), and with every DWARF definition of that name alike.
    let unique_size = |class: &str| {
        if class.contains("(anonymous namespace)") {
            return None;
        }
        let mut sizes = live.sizes.borrow_mut();
        *sizes
            .entry(class.to_string())
            .or_insert_with(|| class_size_named(dwarf, class))
    };
    unique_size(own)?;
    unique_size(name)?;
    unique_size(placing.class)?;
    let whole_size = unique_size(whole)?;
    let start = obj + i128::from(facts.offset_to_top) - i128::from(before);
    let end = start + i128::from(whole_size);
    let at = obj + i128::from(facts.vbase_offset);
    let anchor_at = i128::from(anchor_at);
    let holds = start <= anchor_at
        && anchor_at + i128::from(anchor_size) <= end
        && start <= obj
        && obj < end
        && start <= at
        && at + i128::from(placing.size) <= end;
    if !holds {
        return None;
    }
    // The base placed here must be the one the RTTI lists, where it lists it, among
    // virtual bases that pass [`virtual_places`]; those are checked once per list (#741).
    let cached = live
        .objects
        .borrow()
        .get(&key)
        .and_then(|c| c.places.get(&facts.construction).cloned());
    let places = match cached {
        Some(places) => places,
        None => {
            let places = virtual_places(dwarf, facts, whole, before, &unique_size, live)
                .map(std::rc::Rc::new);
            let mut objects = live.objects.borrow_mut();
            if let Some(c) = objects.get_mut(&key) {
                c.places.insert(facts.construction.clone(), places.clone());
            }
            places
        }
    }?;
    (places.get(placing.class) == Some(&(at - start))).then_some(())?;
    u64::try_from(at).ok()
}

/// The offsets of the virtual bases `facts` lists from the start of the complete object
/// (`whole`, `before` bytes before the object the vtable describes), when they lie apart
/// from each other and from the object's non-virtual layout (#718): a vbase offset
/// landing on a member, a vptr or another virtual base is not where the compiler put the
/// base, whatever the vtable says (a program can rewrite its vtable through `mprotect`).
/// Every virtual base the RTTI lists is laid out with its class's own non-virtual layout;
/// a virtual base appears at one offset only, a dynamic one must hold a genuine vptr
/// there, and only a nearly empty one (a vptr and nothing else) may share the vptr at its
/// own start with another subobject. `None` otherwise. The extents are swept in order of
/// their start (#741), so that a wide class takes about linear time, not quadratic.
fn virtual_places<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    facts: &VtableFacts,
    whole: &str,
    before: u64,
    unique_size: &dyn Fn(&str) -> Option<u64>,
    live: &Live<'_>,
) -> Option<HashMap<String, i128>> {
    let extents_of = |class: &str| {
        let mut extents = live.extents.borrow_mut();
        extents
            .entry(class.to_string())
            .or_insert_with(|| class_extents_named(dwarf, class))
            .clone()
    };
    // `(offset from the complete object's start, extents, nearly empty)` of each group:
    // the complete class first, then each virtual base.
    let mut groups: Vec<(i128, Vec<Extent>, bool)> = vec![(0, extents_of(whole)?, false)];
    let mut places: HashMap<String, i128> = HashMap::new();
    for v in facts.subobjects.iter().filter(|s| s.virtual_base) {
        let place = i128::from(before) + i128::from(v.at);
        match places.get(&v.class) {
            Some(&p) if p == place => continue,
            Some(_) => return None,
            None => {}
        }
        unique_size(&v.class)?;
        let extents = extents_of(&v.class)?;
        let dynamic = extents.iter().any(|e| e.vptr && e.at == 0);
        if dynamic && !v.address_point {
            return None;
        }
        let nearly_empty = dynamic && extents.iter().all(|e| e.vptr);
        places.insert(v.class.clone(), place);
        groups.push((place, extents, nearly_empty));
    }
    // Every extent, `(start, end, group, vptr)`, by start; those still open at each start
    // are the only ones it can overlap. Extents of one group may nest (a member and its
    // own members), so at most that nesting stays open besides the one it is checked with.
    let mut all: Vec<(i128, i128, usize, bool)> = groups
        .iter()
        .enumerate()
        .flat_map(|(g, (place, extents, _))| {
            extents.iter().map(move |e| {
                let from = place + i128::from(e.at);
                (from, from + i128::from(e.size), g, e.vptr)
            })
        })
        .collect();
    all.sort_unstable();
    let mut open: Vec<(i128, i128, usize, bool)> = Vec::new();
    for x in all {
        open.retain(|y| y.1 > x.0);
        for y in &open {
            let overlap = y.2 != x.2 && x.1 > y.0;
            let shared = x.3 && y.3 && x.0 == y.0 && (groups[x.2].2 || groups[y.2].2);
            if overlap && !shared {
                return None;
            }
        }
        open.push(x);
    }
    Some(places)
}

/// How deep [`class_extents_named`] expands members and non-virtual bases: a class
/// nested deeper is refused rather than measured in part (#718). Deep enough for
/// generated hierarchies (#741); each level is one frame of [`collect_members`].
const EXTENT_DEPTH: usize = 256;

/// Bytes that a class's non-virtual layout takes: a data member (of the class or of a
/// non-virtual base, at any depth) or a vptr, at `at` from the class's start.
#[derive(Debug, Clone, Copy)]
struct Extent {
    at: u64,
    size: u64,
    vptr: bool,
}

/// The [`Extent`]s of the class whose scoped name is `name` (its [`rtti_class_key`], so
/// a typed template argument picks among classes gcc names alike, #757), from its first DWARF
/// definition (all of them alike, see [`class_size_named`]); `None` when it is not found.
/// Virtual bases have no offset without a live object, so their members are not among
/// them.
fn class_extents_named(dwarf: &gimli::Dwarf<Reader<'_>>, name: &str) -> Option<Vec<Extent>> {
    let extents = |unit: &gimli::Unit<Reader<'_>>, class: gimli::UnitOffset| {
        let anchor = Anchor::new(dwarf, unit, class, Some(0), None, None, false);
        let mut members = Vec::new();
        collect_members(
            dwarf,
            unit,
            class,
            "",
            Some(0),
            EXTENT_DEPTH,
            None,
            &anchor,
            &mut members,
        )
        .ok()?;
        // Nesting level of a member: its name's `.`s, a vptr's own (`_vptr.L0`) aside.
        let level = |name: &str| name.replace("_vptr.", "_vptr$").matches('.').count();
        // The virtual bases, at any depth: they have no offset without a live object, and
        // neither do their members.
        let virtual_bases: Vec<String> = members
            .iter()
            .filter(|m| m.base == Some(BaseKind::Virtual))
            .map(|m| format!("{}.", m.name))
            .collect();
        let mut extents = Vec::new();
        for m in &members {
            // Members past the nesting limit were not expanded: the layout is incomplete
            // (#718), as it is when any other member has no known offset or size.
            (level(&m.name) < EXTENT_DEPTH).then_some(())?;
            if m.base.is_some() {
                continue;
            }
            if virtual_bases.iter().any(|v| m.name.starts_with(v.as_str())) {
                continue;
            }
            let vptr = m.name.starts_with("_vptr") || m.name.contains("._vptr");
            // A member of a class that is not POD takes its data size (dsize), not its
            // sizeof (#741): as a `[[no_unique_address]]` member, its tail padding may hold
            // a virtual base. Its own members still take theirs.
            let at = m.offset?;
            let size = m.size?.min(m.dsize.unwrap_or(u64::MAX));
            extents.push(Extent { at, size, vptr });
        }
        Some(extents)
    };
    let mut found = None;
    for_each_class_keyed(dwarf, name, &mut |unit, e| {
        found = extents(unit, e.offset());
        found.is_none()
    });
    found
}

/// The data size (Itanium `dsize`: its size without tail padding) of the class definition
/// at `at` in `unit`, when the DWARF shows it is not POD for the purpose of layout (see
/// [`not_layout_pod`]; a POD class's dsize is its sizeof, `None` here). Where the last of
/// its direct parts ends: a data member (a vptr too) with the whole size of its type, an
/// anonymous struct or union as one member, and a non-virtual base with its own dsize, or
/// its whole size when that is not known. Never less than the compiler's dsize, so a
/// placement in what is left is one the compiler can make. `None` with a virtual base
/// (part of the dsize, but placed only in a live object), a bitfield, or a part of
/// unknown offset or size.
fn class_dsize<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    at: gimli::UnitOffset,
    hops: usize,
) -> Option<u64> {
    if hops > 8 || !not_layout_pod(dwarf, unit, at) {
        return None;
    }
    let mut tree = unit.entries_tree(Some(at)).ok()?;
    let root = tree.root().ok()?;
    let mut children = root.children();
    let mut end = 0u64;
    while let Some(child) = children.next().ok()? {
        let e = child.entry();
        let base = match e.tag() {
            gimli::DW_TAG_member if e.attr_value(gimli::DW_AT_declaration).is_none() => false,
            gimli::DW_TAG_inheritance => true,
            _ => continue,
        };
        let virtual_base = e
            .attr_value(gimli::DW_AT_virtuality)
            .is_some_and(|v| v.udata_value() != Some(0));
        if virtual_base || e.attr_value(gimli::DW_AT_bit_size).is_some() {
            return None;
        }
        let location = member_location(e, unit.encoding())?;
        let (other, o) = resolve_ref(dwarf, unit, e.attr_value(gimli::DW_AT_type)?)?;
        let u = other.as_ref().unwrap_or(unit);
        let size = describe_type(dwarf, u, o, 0).1?;
        let size = match base {
            true => aggregate_of(dwarf, u, o, 0)
                .and_then(|(further, b)| {
                    class_dsize(dwarf, further.as_ref().unwrap_or(u), b, hops + 1)
                })
                .map_or(size, |d| d.min(size)),
            false => size,
        };
        end = end.max(location.checked_add(size)?);
    }
    Some(end)
}

/// Whether the DWARF shows that the class definition at `at` in `unit` is not POD for the
/// purpose of layout (the Itanium C++ ABI's C++03 POD), so that a potentially-overlapping
/// (`[[no_unique_address]]`) member of its type may lend its tail padding to other
/// subobjects (#741): it has a base class, a vptr or a virtual function, a non-static
/// data member that is not public, or (DWARF 5, which marks members defaulted in the
/// class) a user-provided constructor or destructor; gcc and clang both reuse the tail
/// padding of each of these. Classes the compilers disagree on (a constructor or
/// destructor `= default` or `= delete` in the class) are not counted. DWARF has no mark
/// for `[[no_unique_address]]`, and clang leaves out member functions nothing uses: a
/// class not shown to be non-POD keeps its tail padding, which refuses a placement there
/// rather than accepting one the compiler would not make. A union is taken for POD.
fn not_layout_pod<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    at: gimli::UnitOffset,
) -> bool {
    let Ok(die) = unit.entry(at) else {
        return false;
    };
    let class = match die.tag() {
        gimli::DW_TAG_class_type => true,
        gimli::DW_TAG_structure_type => false,
        _ => return false,
    };
    let own = die_name(dwarf, unit, &die);
    let own = own.as_deref().map(|n| n.split('<').next().unwrap_or(n));
    let dwarf5 = unit.header.version() >= 5;
    let Ok(mut tree) = unit.entries_tree(Some(at)) else {
        return false;
    };
    let Ok(root) = tree.root() else {
        return false;
    };
    let mut children = root.children();
    while let Ok(Some(child)) = children.next() {
        let e = child.entry();
        let virtual_fn = e
            .attr_value(gimli::DW_AT_virtuality)
            .is_some_and(|v| v.udata_value() != Some(0));
        match e.tag() {
            gimli::DW_TAG_member if e.attr_value(gimli::DW_AT_declaration).is_none() => {
                let name = die_name(dwarf, unit, e);
                if name.as_deref().is_some_and(|n| n.starts_with("_vptr")) {
                    return true;
                }
                // DWARF's default: private in a class, public in a struct.
                let public = match e.attr_value(gimli::DW_AT_accessibility) {
                    Some(gimli::AttributeValue::Accessibility(a)) => a == gimli::DW_ACCESS_public,
                    Some(v) => v.udata_value() == Some(u64::from(gimli::DW_ACCESS_public.0)),
                    None => !class,
                };
                if !public {
                    return true;
                }
            }
            gimli::DW_TAG_inheritance => return true,
            gimli::DW_TAG_subprogram => {
                if virtual_fn {
                    return true;
                }
                let artificial = e.attr_value(gimli::DW_AT_artificial).is_some();
                // `= default` in the class is not user-provided; out of it, it is.
                let defaulted = e.attr_value(gimli::DW_AT_defaulted).is_some_and(|v| {
                    v.udata_value() == Some(u64::from(gimli::DW_DEFAULTED_in_class.0))
                });
                let deleted = e.attr_value(gimli::DW_AT_deleted).is_some();
                let name = die_name(dwarf, unit, e);
                let special = name
                    .as_deref()
                    .is_some_and(|n| n.starts_with('~') || Some(n) == own);
                if dwarf5 && special && !artificial && !defaulted && !deleted {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The DWARF byte size of the class definitions whose scoped name is `name` (`n1::L`,
/// `L`), as a demangled RTTI name spells it (its [`rtti_class_key`], #718, #757: `A<(short)97>`
/// is only the class whose template value parameter is that `short`, whatever gcc named
/// it); `None` when none is found or two differ.
/// Every definition is checked (#718), the scan stopping at the first that differs in
/// its size or its direct members and bases (each one's kind, name, offset or vtable
/// slot, and type), so that two classes sharing a name (an ODR violation) are not taken
/// for one.
fn class_size_named(dwarf: &gimli::Dwarf<Reader<'_>>, name: &str) -> Option<u64> {
    let mut first: Option<ClassShape> = None;
    let mut agree = true;
    let memo = ShapeMemo::default();
    for_each_class_keyed(dwarf, name, &mut |unit, e| {
        let shape = class_shape(dwarf, unit, e, &memo);
        agree &= shape.is_some() && *first.get_or_insert_with(|| shape.clone()) == shape;
        agree
    });
    if !agree {
        return None;
    }
    first.flatten()?.0
}

/// A class definition's size and its direct members and bases: `(tag, name, offset (in
/// bits from the class's start for a bitfield), bit size, virtual base slot, type name)`
/// each.
type ClassShape = Option<(
    Option<u64>,
    Vec<(
        gimli::DwTag,
        Option<String>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
        String,
    )>,
)>;

/// The [`ClassShape`] of the class definition `e` in `unit`; `None` when its children
/// cannot be read.
fn class_shape<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
    memo: &ShapeMemo,
) -> ClassShape {
    let index = OpenDwarf::type_names(dwarf);
    class_shape_at(dwarf, unit, e, index.as_deref(), memo, 0)
}

/// The keys of anonymous classes [`shape_type_key`] has worked out in one lookup (#769),
/// by unit (`.debug_types` or not, offset), DIE offset and anonymous `level`: one
/// reused by many members (`struct { ... } a, b, c;`), nested, is hashed once, not once
/// per path to it. `None` is a class whose shape holds a [`distinct_key`] (a type that
/// could not be read whole, or one past [`MAX_ANONYMOUS_LEVELS`]): each use of it gets a
/// fresh distinct key, as working it out again would.
#[derive(Default)]
struct ShapeMemo(std::cell::RefCell<HashMap<ShapeAt, Option<String>>>);

/// Where [`ShapeMemo`] keeps an anonymous class: in `.debug_types` or not, the unit's
/// offset, the DIE's offset in it, and its anonymous level.
type ShapeAt = (bool, usize, usize, usize);

#[cfg(test)]
thread_local! {
    /// How many anonymous class shapes [`shape_type_key`] has hashed on this thread.
    static ANONYMOUS_SHAPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`class_shape`] of a class `level` anonymous classes deep (an anonymous class is
/// compared by its shape).
fn class_shape_at<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
    index: Option<&TypeNameIndex>,
    memo: &ShapeMemo,
    level: usize,
) -> ClassShape {
    let size = e
        .attr_value(gimli::DW_AT_byte_size)
        .and_then(|v| v.udata_value());
    use gimli::{Reader as _, Section as _};
    let mut kids = Vec::new();
    let little_endian = dwarf.debug_info.reader().endian() == gimli::RunTimeEndian::Little;
    let mut tree = unit.entries_tree(Some(e.offset())).ok()?;
    let root = tree.root().ok()?;
    let mut children = root.children();
    while let Some(child) = children.next().ok()? {
        let m = child.entry();
        let keep = match m.tag() {
            gimli::DW_TAG_member => m.attr_value(gimli::DW_AT_declaration).is_none(),
            gimli::DW_TAG_inheritance => true,
            _ => false,
        };
        if !keep {
            continue;
        }
        let target = m
            .attr_value(gimli::DW_AT_type)
            .and_then(|v| resolve_ref(dwarf, unit, v));
        let type_size = target
            .as_ref()
            .and_then(|(other, o)| describe_type(dwarf, other.as_ref().unwrap_or(unit), *o, 0).1);
        // As producers and DWARF versions differ in writing one layout (#757): a bitfield
        // by its first bit from the class's start, however placed (gcc 5's
        // `DW_AT_data_bit_offset`, gcc 4's `DW_AT_bit_offset`, clang's storage unit and
        // `DW_AT_bit_offset`); a vptr (`_vptr.L` under gcc, `_vptr$L` under clang) by
        // what it is; types by their [`shape_type_key`] (gcc names a base by the class,
        // clang by the typedef it was written as).
        let vptr = die_name(dwarf, unit, m).filter(|n| {
            n.starts_with("_vptr.")
                || n.starts_with("_vptr$")
                || (n.starts_with("_vptr") && m.attr_value(gimli::DW_AT_artificial).is_some())
        });
        let ty = match (&vptr, &target) {
            (Some(_), _) => "_vptr".to_string(),
            (None, Some((other, o))) => shape_type_key(
                dwarf,
                other.as_ref().unwrap_or(unit),
                *o,
                index,
                memo,
                level,
                0,
            ),
            (None, None) => "void".to_string(),
        };
        let location = member_location(m, unit.encoding());
        let bits = m
            .attr_value(gimli::DW_AT_bit_size)
            .and_then(|v| v.udata_value());
        let at = match bits {
            Some(bits) => data_bit_offset(m, little_endian, location, type_size, bits),
            None => location,
        };
        let name = match vptr {
            Some(_) => Some("_vptr".to_string()),
            None => die_name(dwarf, unit, m),
        };
        kids.push((m.tag(), name, at, bits, vbase_slot(m, unit.encoding()), ty));
    }
    Some((size, kids))
}

/// Most anonymous classes nested in one another whose shapes [`class_shape`] compares:
/// one nested deeper gets a [`distinct_key`], so its class is told apart from every other.
const MAX_ANONYMOUS_LEVELS: usize = 16;

/// Most typedefs, qualifiers, pointers, arrays and function types [`shape_type_key`]
/// follows within one level before giving up with a [`distinct_key`].
const MAX_TYPE_HOPS: usize = 64;

/// A type key equal to no other: a type that could not be read whole is never taken for
/// another, so the class holding it is refused rather than merged with one it may not be.
fn distinct_key() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("\u{1}unread#{n}")
}

/// A member's or base's type as [`class_shape`] compares it across units and producers
/// (#757): typedefs, `const`, `volatile` and `restrict` peeled (they do not change a
/// layout, and gcc writes a base written through a typedef as the class, clang as the
/// typedef); a class, union or enumeration by its scoped name (`a::P`, `std::allocator<int>`,
/// templates in [`canonical_type_name`] form), an anonymous one by the typedef naming
/// it, else (a class or union) by a hash of its own [`class_shape`], `level` being how
/// many anonymous classes deep it is (following a type unit stub, typedef or qualifier
/// costs no level, so every producer counts alike; one whose shape holds a
/// [`distinct_key`] gets one too; each kept in `memo`); pointers, references, arrays and
/// function types by what they are built from, a function type with its parameters
/// (`int (int) *` is not `int (long) *`).
fn shape_type_key<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    index: Option<&TypeNameIndex>,
    memo: &ShapeMemo,
    level: usize,
    hops: usize,
) -> String {
    // Typedef, qualifier, pointer, array and function type chains are walked with a
    // stack of steps, not one call per hop (#784): the only recursion left is one
    // anonymous class level ([`class_shape_at`]), so the stack a key takes is bounded by
    // [`MAX_ANONYMOUS_LEVELS`], not by levels times [`MAX_TYPE_HOPS`]. Steps run in the
    // order the calls did, so every key (and every [`distinct_key`]) is the same.
    let mut steps = vec![KeyStep::Key(KeyUnit::Given(unit), offset, hops)];
    let mut keys: Vec<String> = Vec::new();
    while let Some(step) = steps.pop() {
        let (unit, offset, hops) = match step {
            KeyStep::Key(unit, offset, hops) => (unit, offset, hops),
            KeyStep::Done(key) => {
                keys.push(key.unwrap_or_else(distinct_key));
                continue;
            }
            KeyStep::Wrap(wrap) => {
                let inner = keys.pop().unwrap_or_else(distinct_key);
                let key = match wrap {
                    KeyWrap::Typedef(unit, offset) => {
                        let anonymous = ["<anon>", "union <anon>", "enum <anon>"]
                            .iter()
                            .any(|a| inner.starts_with(a));
                        match anonymous {
                            true => scoped_type_key(dwarf, &unit, offset, index).unwrap_or(inner),
                            false => inner,
                        }
                    }
                    KeyWrap::Prefix(prefix) => format!("{prefix}{inner}"),
                    KeyWrap::Suffix(suffix) => format!("{inner}{suffix}"),
                    KeyWrap::Member => {
                        let class = keys.pop().unwrap_or_else(distinct_key);
                        format!("{inner} {class}::*")
                    }
                    KeyWrap::Function(n) => {
                        let params = keys.split_off(keys.len().saturating_sub(n));
                        format!("{inner} ({})", params.join(", "))
                    }
                };
                keys.push(key);
                continue;
            }
        };
        if hops > MAX_TYPE_HOPS {
            keys.push(distinct_key());
            continue;
        }
        if let Some((tu, to)) = signature_target(dwarf, &unit, offset) {
            steps.push(KeyStep::Key(
                KeyUnit::Reached(std::rc::Rc::new(tu)),
                to,
                hops + 1,
            ));
            continue;
        }
        let Ok(die) = unit.entry(offset) else {
            keys.push(distinct_key());
            continue;
        };
        // The step working out the key of the type an attribute of `die` names.
        let follow = |v: Option<gimli::AttributeValue<Reader<'a>>>| match v {
            Some(v) => match resolve_ref(dwarf, &unit, v) {
                Some((None, o)) => KeyStep::Key(unit.clone(), o, hops + 1),
                Some((Some(other), o)) => {
                    KeyStep::Key(KeyUnit::Reached(std::rc::Rc::new(other)), o, hops + 1)
                }
                None => KeyStep::Done(None),
            },
            None => KeyStep::Done(Some("void".to_string())),
        };
        // `die`'s key built by `wrap` from the keys of `firsts`, in order, then of the
        // type it is built from.
        let mut wrapped = |wrap, firsts: Vec<_>| {
            let inner = follow(die.attr_value(gimli::DW_AT_type));
            steps.push(KeyStep::Wrap(wrap));
            steps.push(inner);
            steps.extend(firsts.into_iter().rev());
        };
        match die.tag() {
            gimli::DW_TAG_typedef => wrapped(KeyWrap::Typedef(unit.clone(), offset), vec![]),
            gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_restrict_type
            | gimli::DW_TAG_shared_type
            | gimli::DW_TAG_immutable_type => steps.push(follow(die.attr_value(gimli::DW_AT_type))),
            gimli::DW_TAG_atomic_type => wrapped(KeyWrap::Prefix("_Atomic "), vec![]),
            gimli::DW_TAG_pointer_type => wrapped(KeyWrap::Suffix(" *".into()), vec![]),
            gimli::DW_TAG_reference_type => wrapped(KeyWrap::Suffix(" &".into()), vec![]),
            gimli::DW_TAG_rvalue_reference_type => wrapped(KeyWrap::Suffix(" &&".into()), vec![]),
            gimli::DW_TAG_ptr_to_member_type => {
                let class = match die.attr_value(gimli::DW_AT_containing_type) {
                    Some(v) => follow(Some(v)),
                    None => KeyStep::Done(None),
                };
                wrapped(KeyWrap::Member, vec![class])
            }
            gimli::DW_TAG_array_type => {
                let bounds: String = array_counts(&unit, offset)
                    .iter()
                    .map(|c| format!("[{}]", c.map(|c| c.to_string()).unwrap_or_default()))
                    .collect();
                wrapped(KeyWrap::Suffix(bounds), vec![])
            }
            gimli::DW_TAG_subroutine_type => {
                let mut params = Vec::new();
                if let Ok(mut tree) = unit.entries_tree(Some(offset)) {
                    if let Ok(root) = tree.root() {
                        let mut kids = root.children();
                        while let Ok(Some(k)) = kids.next() {
                            let p = k.entry();
                            match p.tag() {
                                gimli::DW_TAG_formal_parameter => {
                                    params.push(match p.attr_value(gimli::DW_AT_type) {
                                        Some(v) => follow(Some(v)),
                                        None => KeyStep::Done(None),
                                    })
                                }
                                gimli::DW_TAG_unspecified_parameters => {
                                    params.push(KeyStep::Done(Some("...".into())))
                                }
                                _ => {}
                            }
                        }
                    }
                }
                wrapped(KeyWrap::Function(params.len()), params)
            }
            gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type => {
                let union = match die.tag() {
                    gimli::DW_TAG_union_type => "union ",
                    _ => "",
                };
                let named = match die.attr_value(gimli::DW_AT_name) {
                    Some(_) => scoped_type_key(dwarf, &unit, offset, index),
                    None => None,
                };
                if let Some(name) = named {
                    keys.push(format!("{union}{name}"));
                    continue;
                }
                // An anonymous one by what it holds, one level down.
                if level >= MAX_ANONYMOUS_LEVELS {
                    keys.push(format!("{union}<anon>{}", distinct_key()));
                    continue;
                }
                // Its shape depends on nothing but the DIE and `level` (its members start
                // their own hops afresh), so it is worked out once per lookup (#769).
                let at = (in_types(&unit), unit.header.offset().0, offset.0, level);
                let held = memo.0.borrow().get(&at).cloned();
                let hashed = match held {
                    Some(hashed) => hashed,
                    None => {
                        #[cfg(test)]
                        ANONYMOUS_SHAPES.with(|n| n.set(n.get() + 1));
                        let shape = class_shape_at(dwarf, &unit, &die, index, memo, level + 1);
                        // One holding a distinct key is never equal to another: kept as
                        // such, not as a hash that a later use would share.
                        let unread = shape
                            .as_ref()
                            .is_some_and(|(_, kids)| kids.iter().any(|k| k.5.contains('\u{1}')));
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        shape.hash(&mut h);
                        let hashed = (!unread).then(|| format!("#{:016x}", h.finish()));
                        memo.0.borrow_mut().insert(at, hashed.clone());
                        hashed
                    }
                };
                keys.push(match hashed {
                    Some(hash) => format!("{union}<anon>{hash}"),
                    None => format!("{union}<anon>{}", distinct_key()),
                });
            }
            gimli::DW_TAG_enumeration_type => keys.push(format!(
                "enum {}",
                scoped_type_key(dwarf, &unit, offset, index).unwrap_or_else(|| "<anon>".into())
            )),
            _ => keys.push(match die_name(dwarf, &unit, &die) {
                Some(name) => canonical_type_name(&name),
                None => distinct_key(),
            }),
        }
    }
    keys.pop().unwrap_or_else(distinct_key)
}

/// A unit [`shape_type_key`] walks: the one it was asked in, or one a reference reached.
#[derive(Clone)]
enum KeyUnit<'u, 'a> {
    Given(&'u gimli::Unit<Reader<'a>>),
    Reached(std::rc::Rc<gimli::Unit<Reader<'a>>>),
}

impl<'a> std::ops::Deref for KeyUnit<'_, 'a> {
    type Target = gimli::Unit<Reader<'a>>;

    fn deref(&self) -> &Self::Target {
        match self {
            KeyUnit::Given(unit) => unit,
            KeyUnit::Reached(unit) => unit,
        }
    }
}

/// One step of [`shape_type_key`]'s walk.
enum KeyStep<'u, 'a> {
    /// The key of the type at a DIE, so many hops in.
    Key(KeyUnit<'u, 'a>, gimli::UnitOffset, usize),
    /// A key already known (`None`: a [`distinct_key`], made when the step is reached).
    Done(Option<String>),
    /// A key built from the keys last worked out.
    Wrap(KeyWrap<'u, 'a>),
}

/// How [`shape_type_key`] builds a key from the key of the type it is built from (the
/// last worked out) and, for some, the keys worked out before it.
enum KeyWrap<'u, 'a> {
    /// A typedef at a DIE: its scoped name when it names an anonymous type.
    Typedef(KeyUnit<'u, 'a>, gimli::UnitOffset),
    Prefix(&'static str),
    Suffix(String),
    /// A pointer to member, after the key of its class.
    Member,
    /// A function type, after the keys of its so many parameters.
    Function(usize),
}

/// The scoped name of the type at `offset` as [`shape_type_key`] keys it, from the file's
/// index when it has one.
fn scoped_type_key<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    index: Option<&TypeNameIndex>,
) -> Option<String> {
    let held = index
        .filter(|i| i.complete)
        .and_then(|i| i.scoped_at(in_types(unit), unit.header.offset().0, offset));
    let name = held.or_else(|| qualified_name(dwarf, unit, offset))?;
    let name = name.trim_start_matches("::");
    (!name.is_empty()).then(|| canonical_type_name(name))
}

/// The element counts of the array type at `offset`, outermost first (`int m[2][3]`:
/// 2, 3), one unknown when it has none.
fn array_counts(unit: &gimli::Unit<Reader<'_>>, offset: gimli::UnitOffset) -> Vec<Option<u64>> {
    let mut counts: Vec<Option<u64>> = Vec::new();
    if let Ok(mut tree) = unit.entries_tree(Some(offset)) {
        if let Ok(root) = tree.root() {
            let mut kids = root.children();
            while let Ok(Some(k)) = kids.next() {
                let e = k.entry();
                if e.tag() == gimli::DW_TAG_subrange_type {
                    counts.push(
                        e.attr_value(gimli::DW_AT_count)
                            .and_then(|v| v.udata_value())
                            .or_else(|| {
                                e.attr_value(gimli::DW_AT_upper_bound)
                                    .and_then(|v| v.udata_value())
                                    // gcc's `int pad[0]` has upper bound -1: 0
                                    // elements, not an overflow (#741).
                                    .map(|u| u.wrapping_add(1))
                            }),
                    );
                }
            }
        }
    }
    if counts.is_empty() {
        counts.push(None);
    }
    counts
}

/// The C++ name a scope path spells without a leading `::` (`n1::L`, `(anonymous
/// namespace)::X`); `None` when its last step has no name.
fn path_name(path: &[ScopeStep]) -> Option<String> {
    let steps: Vec<String> = path
        .iter()
        .filter(|(t, _)| *t != gimli::DW_TAG_compile_unit)
        .map(|(t, n)| match (*t, n.is_empty()) {
            (gimli::DW_TAG_namespace, true) => "(anonymous namespace)".to_string(),
            _ => n.clone(),
        })
        .collect();
    steps.last().filter(|n| !n.is_empty())?;
    Some(steps.join("::"))
}

/// An integer or character constant template argument (#757): its type when known
/// (canonical, `short`, `unsigned long`, `char`, `wchar_t`, `bool`) and value. From the
/// DWARF, the width and signedness of the type, the value read in them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Literal {
    ty: Option<String>,
    value: i128,
    bits: Option<(u32, bool)>,
}

/// A template argument: a [`Literal`], or anything else in [`canonical_type_name`] form.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateArg {
    Literal(Literal),
    Other(String),
}

/// The builtin type words a literal's cast may name.
const LITERAL_TYPE_WORDS: [&str; 14] = [
    "signed", "unsigned", "short", "long", "int", "char", "bool", "__int128", "wchar_t", "char8_t",
    "char16_t", "char32_t", "double", "float",
];

/// `value` read as a `bits`-wide integer, signed or not.
fn wrap_to(value: i128, bits: u32, signed: bool) -> i128 {
    if bits == 0 || bits >= 128 {
        return value;
    }
    let raw = (value as u128) & ((1u128 << bits) - 1);
    match signed && (raw >> (bits - 1)) & 1 == 1 {
        true => raw as i128 - (1i128 << bits),
        false => raw as i128,
    }
}

/// A template argument spelled as an integer or character constant (#757), with the
/// type its spelling gives: a builtin cast (`(short)97`, `(signed char)-1`), an integer
/// suffix (`97u` is `unsigned int`, `97l` `long`, `97ul` `unsigned long`, `97ll` `long
/// long`), a character literal (`'a'` is `char`, `L'a'` `wchar_t`, `u'a'` `char16_t`,
/// `U'a'` `char32_t`, `u8'a'` `char8_t`) or `true` / `false` (`bool`). A plain integer
/// (`97`, `0x61`) has no type: it stands for a parameter of any type with that value.
/// `None` for anything else.
fn literal_arg(raw: &str) -> Option<Literal> {
    let s = raw.trim();
    let (cast, rest) = match s.strip_prefix('(') {
        Some(r) => {
            let close = r.find(')')?;
            let ty = canonical_type_name(&r[..close]);
            let builtin = !ty.is_empty() && ty.split(' ').all(|w| LITERAL_TYPE_WORDS.contains(&w));
            if !builtin {
                return None;
            }
            (Some(ty), r[close + 1..].trim())
        }
        None => (None, s),
    };
    let typed = |ty: &str, value: i128| {
        Some(Literal {
            ty: Some(cast.clone().unwrap_or_else(|| ty.to_string())),
            value,
            bits: None,
        })
    };
    match rest {
        "true" => return typed("bool", 1),
        "false" => return typed("bool", 0),
        _ => {}
    }
    for (prefix, ty) in [
        ("u8", "char8_t"),
        ("L", "wchar_t"),
        ("u", "char16_t"),
        ("U", "char32_t"),
        ("", "char"),
    ] {
        if let Some(quoted) = rest.strip_prefix(prefix).filter(|q| q.starts_with('\'')) {
            return typed(ty, i128::from(char_literal(quoted, char_max(prefix))?));
        }
    }
    let (negative, digits) = match rest.strip_prefix('-') {
        Some(d) => (true, d.trim_start()),
        None => (false, rest),
    };
    if !digits.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    // The magnitude read whole, so that `-2^127` (`__int128`'s least value) is one.
    let magnitude: u128 = integer_literal(digits)?.parse().ok()?;
    let value = match (negative, i128::try_from(magnitude)) {
        (false, Ok(v)) => v,
        (true, Ok(v)) => -v,
        (true, Err(_)) if magnitude == 1u128 << 127 => i128::MIN,
        _ => return None,
    };
    // An `unsigned __int128` past `__int128` is read by its spelling, not as a literal.
    if value < 0 && cast.as_deref() == Some("unsigned __int128") {
        return None;
    }
    Some(Literal {
        ty: cast.or(suffix_type(digits).map(str::to_string)),
        value,
        bits: None,
    })
}

/// The type an integer literal's suffix gives it (`97u` is `unsigned int`, `97l`
/// `long`, `97ULL` `unsigned long long`); `None` without one.
fn suffix_type(digits: &str) -> Option<&'static str> {
    let suffix: String = digits
        .chars()
        .rev()
        .take_while(|c| matches!(c, 'u' | 'U' | 'l' | 'L'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let longs = suffix.matches('l').count();
    match (suffix.contains('u'), longs) {
        (false, 0) => None,
        (true, 0) => Some("unsigned int"),
        (true, 1) => Some("unsigned long"),
        (true, _) => Some("unsigned long long"),
        (false, 1) => Some("long"),
        (false, _) => Some("long long"),
    }
}

/// A template argument as a name spells it.
fn name_arg(raw: &str) -> TemplateArg {
    match literal_arg(raw) {
        Some(l) => TemplateArg::Literal(l),
        None => TemplateArg::Other(canonical_type_name(raw)),
    }
}

/// A name whose last component has template arguments (`n1::A<97, int>`), split into
/// what precedes its `<` and its top-level arguments, trimmed; `None` when the name does
/// not end with that argument list.
fn template_split(name: &str) -> Option<(&str, Vec<&str>)> {
    let name = name.trim_end();
    if !name.ends_with('>') {
        return None;
    }
    let (mut angle, mut paren) = (0usize, 0usize);
    let (mut quote, mut escape) = (false, false);
    let mut open = None;
    let mut commas = Vec::new();
    for (i, c) in name.char_indices() {
        if quote {
            match (escape, c) {
                (true, _) => escape = false,
                (false, '\\') => escape = true,
                (false, '\'') => quote = false,
                _ => {}
            }
            continue;
        }
        match c {
            '\'' => quote = true,
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '<' if paren == 0 => {
                if angle == 0 {
                    open = Some(i);
                    commas.clear();
                }
                angle += 1;
            }
            '>' if paren == 0 => angle = angle.checked_sub(1)?,
            ',' if paren == 0 && angle == 1 => commas.push(i),
            _ => {}
        }
    }
    if angle != 0 || quote {
        return None;
    }
    let open = open?;
    let close = name.len() - 1;
    let mut args = Vec::new();
    let mut from = open + 1;
    for c in commas {
        args.push(name[from..c].trim());
        from = c + 1;
    }
    args.push(name[from..close].trim());
    if args == [""] {
        args.clear();
    }
    Some((&name[..open], args))
}

/// The name without its template argument lists (`n1::A<x::y>::B` is `n1::A::B`).
fn outside_arguments(name: &str) -> String {
    let mut depth = 0usize;
    let mut out = String::new();
    for c in name.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// The last `::` component of a scoped name, template arguments kept (`n1::A<x::y>` is
/// `A<x::y>`).
fn last_component(name: &str) -> &str {
    let mut depth = 0usize;
    let mut start = 0;
    let bytes = name.as_bytes();
    for (i, c) in name.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ':' if depth == 0 && bytes.get(i + 1) == Some(&b':') => start = i + 2,
            _ => {}
        }
    }
    &name[start.min(name.len())..]
}

/// What precedes a name's first `<`, spaces dropped.
fn name_head(name: &str) -> String {
    name.split('<')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// The template arguments of a class definition, in order, from its template parameter
/// DIEs (a parameter pack's elements in its place): for an integer, character or `bool`
/// value parameter, its type and value; `None` for any other parameter. `None` when the
/// definition (or the declaration it completes) has no template parameter DIEs.
fn template_literals<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    hops: usize,
) -> Option<Vec<Option<Literal>>> {
    fn params<'a>(
        dwarf: &gimli::Dwarf<Reader<'a>>,
        unit: &gimli::Unit<Reader<'a>>,
        node: gimli::EntriesTreeNode<'_, '_, Reader<'a>>,
        out: &mut Vec<Option<Literal>>,
        any: &mut bool,
    ) -> Option<()> {
        let mut children = node.children();
        while let Some(child) = children.next().ok()? {
            match child.entry().tag() {
                gimli::DW_TAG_template_type_parameter
                | gimli::DW_TAG_GNU_template_template_param => {
                    *any = true;
                    out.push(None);
                }
                gimli::DW_TAG_template_value_parameter => {
                    *any = true;
                    out.push(value_literal(dwarf, unit, child.entry()));
                }
                gimli::DW_TAG_GNU_template_parameter_pack => {
                    *any = true;
                    params(dwarf, unit, child, out, any)?;
                }
                _ => {}
            }
        }
        Some(())
    }
    let mut tree = unit.entries_tree(Some(offset)).ok()?;
    let root = tree.root().ok()?;
    let spec = root.entry().attr_value(gimli::DW_AT_specification);
    let (mut out, mut any) = (Vec::new(), false);
    params(dwarf, unit, root, &mut out, &mut any)?;
    if any {
        return Some(out);
    }
    // A definition outside its scope may leave its parameters to its declaration.
    let (other, o) = resolve_ref(dwarf, unit, spec.filter(|_| hops < 4)?)?;
    template_literals(dwarf, other.as_ref().unwrap_or(unit), o, hops + 1)
}

/// Whether two definitions' template value parameters tell them apart (#757): both
/// lists hold one entry for each parameter and some constant differs in type or value.
/// Lists of other lengths (a producer leaving parameters out: gcc writes no `bool`
/// value parameter for libstdc++'s `_Storage<int, true>`, clang does) and parameters
/// without a constant on one side do not.
fn literals_conflict(a: &Option<Vec<Option<Literal>>>, b: &Option<Vec<Option<Literal>>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) if a.len() == b.len() => a
            .iter()
            .zip(b)
            .any(|(x, y)| matches!((x, y), (Some(x), Some(y)) if x != y)),
        _ => false,
    }
}

/// The canonical name of the builtin type of a template value parameter `e`, through
/// typedefs and qualifiers (#773); `None` for another type.
fn value_type_name<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
) -> Option<String> {
    let (mut held, mut at) = resolve_ref(dwarf, unit, e.attr_value(gimli::DW_AT_type)?)?;
    for _ in 0..8 {
        let u = held.as_ref().unwrap_or(unit);
        let die = u.entry(at).ok()?;
        match die.tag() {
            gimli::DW_TAG_base_type => {
                let name = die_name(dwarf, u, &die)?;
                return Some(canonical_type_name(&name));
            }
            gimli::DW_TAG_typedef | gimli::DW_TAG_const_type | gimli::DW_TAG_volatile_type => {
                let (next, o) = resolve_ref(dwarf, u, die.attr_value(gimli::DW_AT_type)?)?;
                if next.is_some() {
                    held = next;
                }
                at = o;
            }
            _ => return None,
        }
    }
    None
}

/// The [`Literal`] of a `DW_TAG_template_value_parameter` whose type is an integer,
/// character or `bool` type and that has a constant value.
fn value_literal<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
) -> Option<Literal> {
    let raw = match e.attr_value(gimli::DW_AT_const_value)? {
        gimli::AttributeValue::Sdata(v) => i128::from(v),
        gimli::AttributeValue::Flag(v) => i128::from(v),
        // A 128-bit constant is a block (or `DW_FORM_data16`) of its bytes in the
        // target's order; its type's width and signedness are applied below.
        gimli::AttributeValue::Block(b) => {
            let bytes = b.slice();
            if bytes.is_empty() || bytes.len() > 16 {
                return None;
            }
            let mut v = 0u128;
            for (i, x) in bytes.iter().enumerate() {
                let at = match gimli::Reader::endian(&b) == gimli::RunTimeEndian::Big {
                    true => bytes.len() - 1 - i,
                    false => i,
                };
                v |= u128::from(*x) << (8 * at);
            }
            v as i128
        }
        v => i128::from(v.udata_value()?),
    };
    let (other, mut at) = resolve_ref(dwarf, unit, e.attr_value(gimli::DW_AT_type)?)?;
    let mut held = other;
    for _ in 0..8 {
        let u = held.as_ref().unwrap_or(unit);
        let die = u.entry(at).ok()?;
        match die.tag() {
            gimli::DW_TAG_base_type => {
                let name = die_name(dwarf, u, &die)?;
                let size = die.attr_value(gimli::DW_AT_byte_size)?.udata_value()?;
                let signed = match die.attr_value(gimli::DW_AT_encoding)? {
                    gimli::AttributeValue::Encoding(gimli::DW_ATE_signed)
                    | gimli::AttributeValue::Encoding(gimli::DW_ATE_signed_char) => true,
                    gimli::AttributeValue::Encoding(
                        gimli::DW_ATE_unsigned
                        | gimli::DW_ATE_unsigned_char
                        | gimli::DW_ATE_boolean
                        | gimli::DW_ATE_UTF,
                    ) => false,
                    _ => return None,
                };
                let bits = u32::try_from(size.checked_mul(8)?).ok()?;
                // An `unsigned __int128` past `__int128` is read by its spelling, as
                // the request's is (see [`literal_arg`]).
                if !signed && bits >= 128 && raw < 0 {
                    return None;
                }
                // C's `_Bool` is C++'s `bool`.
                let name = match name.as_str() {
                    "_Bool" => "bool".to_string(),
                    _ => name,
                };
                return Some(Literal {
                    ty: Some(canonical_type_name(&name)),
                    value: wrap_to(raw, bits, signed),
                    bits: Some((bits, signed)),
                });
            }
            gimli::DW_TAG_typedef | gimli::DW_TAG_const_type | gimli::DW_TAG_volatile_type => {
                let (next, o) = resolve_ref(dwarf, u, die.attr_value(gimli::DW_AT_type)?)?;
                if next.is_some() {
                    held = next;
                }
                at = o;
            }
            _ => return None,
        }
    }
    None
}

/// A definition's template arguments: from its parameter DIEs (`lits`, when there is one
/// for each argument its name spells) where they give a constant, else as `args` spell
/// them.
fn die_args(args: &[&str], lits: Option<&[Option<Literal>]>) -> Vec<TemplateArg> {
    let lits = lits.filter(|l| l.len() == args.len());
    args.iter()
        .enumerate()
        .map(|(i, a)| match lits.and_then(|l| l[i].clone()) {
            Some(l) => TemplateArg::Literal(l),
            None => name_arg(a),
        })
        .collect()
}

/// Whether a request's last template component (what precedes `<`, and its arguments)
/// names a definition's (#757): the same name and argument count, each argument alike
/// once spelled one way; a literal with a type only a parameter of that type and value
/// (the request's value read in the parameter's width), an untyped one a parameter of
/// any type with that value.
fn asks_for(req: &(&str, Vec<TemplateArg>), cand: &(&str, Vec<TemplateArg>)) -> bool {
    canonical_type_name(req.0) == canonical_type_name(cand.0)
        && req.1.len() == cand.1.len()
        && req.1.iter().zip(&cand.1).all(|pair| match pair {
            (TemplateArg::Literal(r), TemplateArg::Literal(c)) => match (&r.ty, &c.ty) {
                (None, _) => r.value == c.value,
                (Some(rt), Some(ct)) => {
                    let value = match c.bits {
                        Some((bits, signed)) => wrap_to(r.value, bits, signed),
                        None => r.value,
                    };
                    rt == ct && value == c.value
                }
                (Some(_), None) => false,
            },
            (TemplateArg::Other(r), TemplateArg::Other(c)) => r == c,
            _ => false,
        })
}

/// A template name spelled with each literal argument's type (#757): `A<(short)97>`,
/// `A<(char)97>`, `NT<(char)97,true>`; other arguments in [`canonical_type_name`] form.
/// An untyped literal is `(int)` with `untyped_int` (as the demangler leaves an `int`),
/// else its bare value.
fn spelled_template(head: &str, args: &[TemplateArg], untyped_int: bool) -> String {
    let args: Vec<String> = args
        .iter()
        .map(|a| match a {
            TemplateArg::Literal(Literal {
                ty: Some(t), value, ..
            }) if t == "bool" => (*value != 0).to_string(),
            TemplateArg::Literal(Literal {
                ty: Some(t), value, ..
            }) => format!("({t}){value}"),
            TemplateArg::Literal(Literal { value, .. }) if untyped_int => format!("(int){value}"),
            TemplateArg::Literal(Literal { value, .. }) => value.to_string(),
            TemplateArg::Other(o) => o.clone(),
        })
        .collect();
    format!("{}<{}>", canonical_type_name(head), args.join(","))
}

/// The name a class is matched by between a demangled RTTI name and the DWARF (#757):
/// [`canonical_type_name`] form, except that its own template arguments that are
/// integer or character constants carry their type, so `A<(short)97>` and `A<97>` (an
/// `int`, as the demangler writes it) stay two classes. The DWARF side is
/// [`die_class_key`].
pub fn rtti_class_key(name: &str) -> String {
    match template_split(name) {
        Some((head, args)) => {
            let args: Vec<TemplateArg> = args.into_iter().map(name_arg).collect();
            spelled_template(head, &args, true)
        }
        None => canonical_if_template(name),
    }
}

/// [`rtti_class_key`] of the class definition at `offset` in `unit` with scoped name
/// `name`: a constant template argument's type and value come from its template
/// parameter DIE, as gcc's name (`A<97>` for a `short` 97) does not tell them.
fn die_class_key<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    name: &str,
) -> String {
    match template_split(name) {
        Some((head, args)) => {
            let lits = template_literals(dwarf, unit, offset, 0);
            spelled_template(head, &die_args(&args, lits.as_deref()), false)
        }
        None => canonical_if_template(name),
    }
}

/// Whether the class definition `e` in `unit`, with scoped name `path`, has the
/// [`rtti_class_key`] `key`.
fn has_class_key<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
    path: &str,
    key: &str,
) -> bool {
    match path.contains('<') {
        false => path == key,
        true => {
            name_head(path) == name_head(key) && die_class_key(dwarf, unit, e.offset(), path) == key
        }
    }
}

/// Whether two spellings of a C++ type or member path name the same thing (#718): equal,
/// or, when either holds template arguments, equal once both are in
/// [`canonical_type_name`] form, so `Box<long, 3>`, `Box<long int,3>` and `Box<long int,
/// 3>` are one class, and `Box<Box<char, 1> >` is `Box<Box<char,1>>`.
pub fn same_type_spelling(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // What precedes the first template argument list is spelled alike, spaces aside.
    let head = |s: &str| {
        let head = s.split('<').next().unwrap_or_default();
        head.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    (a.contains('<') || b.contains('<'))
        && head(a) == head(b)
        && canonical_type_name(a) == canonical_type_name(b)
}

/// [`canonical_type_name`] of a name with template arguments; any other name as it is.
fn canonical_if_template(name: &str) -> String {
    match name.contains('<') {
        true => canonical_type_name(name),
        false => name.to_string(),
    }
}

/// One spelling of a C++ type name (#718), whichever compiler or demangler wrote it:
/// gcc's DWARF (`Box<long int, 3>`, `NT<'a', true, 7>`, `P1<const ns::In>`), clang's
/// (`Box<long, 3>`, `NT<'a', true, 7U>`) and a demangled RTTI name (`Box<long, 3>`,
/// `NT<(char)97, true, (unsigned int)7>`, `P1<ns::In const>`) all read alike. Spaces
/// remain only between two words (`unsigned int`, `(anonymous namespace)`), so `> >` is
/// `>>`; each builtin type has one spelling (`long int`, `signed long` and `long` are
/// `long`; `long unsigned int` and `unsigned long` are `unsigned long`; `unsigned` is
/// `unsigned int`; `short int` is `short`; `signed char` stays apart from `char`); an
/// integer literal is decimal without suffix (`7U`, `0x7` and `7` are `7`), and so is a
/// cast of one to an integer type, read in its width (`(unsigned int)7` is `7`,
/// `(unsigned)-1` `4294967295`); a wide character literal is its integer too; a character literal, or a cast
/// of an integer to `char`, is a character spelled by its code, which stays apart from
/// the integer (`'a'`, `'\x61'` and `(char)97` are `(char)97`, not `97`; gcc's
/// `'\37777777777'`, `'\377'` and `(char)-1` are `(char)255`); `const` /
/// `volatile` follow the type they qualify (`const char *` is `char const*`); `&&`
/// stays apart from `& &`. Only ASCII letters and digits make words. An enumerator
/// template argument is not resolved: gcc and the demangler write `(E)1`, and a DWARF
/// naming the enumerator (`E1`) does not match it. Dropping integer suffixes can make
/// two classes of a `template <auto V>` (`A<7>`, `A<7U>`) read alike; lookups then
/// refuse rather than pick one.
pub fn canonical_type_name(name: &str) -> String {
    canonical_spelling(name, false)
}

/// [`canonical_type_name`] keeping the type of each integer or character constant
/// (#773): a cast to an integer type other than `int`, an integer suffix and a wide
/// character literal are spelled as a cast of the value read in that type's width
/// (`(unsigned int)4294967295` for `(unsigned)-1` and clang's `4294967295U`,
/// `(wchar_t)97` for `L'a'`, `(short)-1` for `(short)65535`). clang names classes this
/// way, so it tells apart the nested arguments it names apart (`Box<X<L'a'> >` and
/// `Box<X<97> >`), which [`canonical_type_name`], reading as gcc names them, does not.
fn typed_type_name(name: &str) -> String {
    canonical_spelling(name, true)
}

/// The width in bits and signedness of a builtin integer type in [`canonical_type_name`]
/// spelling, with the wide character types (x86-64: a signed 32-bit `wchar_t`); `None`
/// for any other type.
fn integer_width(ty: &str) -> Option<(u32, bool)> {
    Some(match ty {
        "short" => (16, true),
        "unsigned short" => (16, false),
        "int" => (32, true),
        "unsigned int" => (32, false),
        "long" | "long long" => (64, true),
        "unsigned long" | "unsigned long long" => (64, false),
        "__int128" => (128, true),
        "unsigned __int128" => (128, false),
        "wchar_t" => (32, true),
        "char8_t" => (8, false),
        "char16_t" => (16, false),
        "char32_t" => (32, false),
        _ => return None,
    })
}

/// An integer literal's decimal digits (`-` first when negative) read in a `bits`-wide
/// integer, signed or not, as C++ converts it: whether it is negative, and its
/// magnitude. `None` for digits that are no integer of up to 128 bits.
fn wrap_digits(digits: &str, bits: u32, signed: bool) -> Option<(bool, u128)> {
    let (negative, magnitude) = match digits.strip_prefix('-') {
        Some(m) => (true, m.parse::<u128>().ok()?),
        None => (false, digits.parse::<u128>().ok()?),
    };
    let bits = bits.clamp(1, 128);
    let mask = if bits == 128 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    };
    let value = match negative {
        true => magnitude.wrapping_neg() & mask,
        false => magnitude & mask,
    };
    match signed && value >> (bits - 1) & 1 == 1 {
        true if bits == 128 => Some((true, value.wrapping_neg())),
        true => Some((true, (1u128 << bits) - value)),
        false => Some((false, value)),
    }
}

/// [`canonical_type_name`], or with `typed` [`typed_type_name`].
fn canonical_spelling(name: &str, typed: bool) -> String {
    #[derive(Clone, PartialEq)]
    enum Tok {
        Word(String),
        Num(String),
        Punct(String),
    }
    const BUILTIN: [&str; 10] = [
        "signed", "unsigned", "short", "long", "int", "char", "double", "float", "__int128", "bool",
    ];
    let is_word = |t: &Tok| matches!(t, Tok::Word(_) | Tok::Num(_));
    // A character's one form: `(char)97`.
    let char_tokens = |code: u32| {
        [
            Tok::Punct("(".into()),
            Tok::Word("char".into()),
            Tok::Punct(")".into()),
            Tok::Num(code.to_string()),
        ]
    };
    let word = |t: &Tok, w: &str| matches!(t, Tok::Word(x) if x == w);
    // Tokens.
    let chars: Vec<char> = name.chars().collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            toks.push(Tok::Word(chars[start..i].iter().collect()));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric()
                    || chars[i] == '_'
                    || (chars[i] == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit)))
            {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            // Typed, a suffix is the literal's type: `97U` is `(unsigned int)97`, and
            // clang's `-1L` is `(long)-1`.
            let suffixed = suffix_type(&raw).filter(|_| typed);
            match (suffixed, integer_literal(&raw)) {
                (Some(ty), Some(value)) => {
                    let negative = matches!(toks.last(), Some(Tok::Punct(m)) if m == "-");
                    if negative {
                        toks.pop();
                    }
                    toks.push(Tok::Punct("(".into()));
                    toks.extend(ty.split(' ').map(|w| Tok::Word(w.into())));
                    toks.push(Tok::Punct(")".into()));
                    if negative {
                        toks.push(Tok::Punct("-".into()));
                    }
                    toks.push(Tok::Num(value));
                }
                (_, value) => toks.push(Tok::Num(value.unwrap_or(raw))),
            }
        } else if c == '\'' {
            // A character literal, up to its closing quote.
            let start = i;
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                i += if chars[i] == '\\' { 2 } else { 1 };
            }
            i = (i + 1).min(chars.len());
            let raw: String = chars[start..i].iter().collect();
            // Kept a character, apart from integers: `'a'` is `(char)97`, a form that
            // reads back as itself. A literal Petard does not read (`'97'`, of several
            // characters) stays as written, which no character's form is.
            // Its prefix (`L'a'`, `u8'a'`) is the word just before it.
            let prefix = match toks.last() {
                Some(Tok::Word(w))
                    if start > 0
                        && !chars[start - 1].is_whitespace()
                        && matches!(w.as_str(), "u8" | "L" | "u" | "U") =>
                {
                    w.clone()
                }
                _ => String::new(),
            };
            if !prefix.is_empty() {
                toks.pop();
            }
            let wide = match prefix.as_str() {
                "L" => "wchar_t",
                "u" => "char16_t",
                "U" => "char32_t",
                _ => "char8_t",
            };
            match (char_literal(&raw, char_max(&prefix)), prefix.as_str()) {
                (Some(code), "") => toks.extend(char_tokens(code)),
                // A wide character is the integer of its code read in its type, as gcc
                // names it (`A<1635>` for `A<L'\x663'>`, where clang writes
                // `A<L'٣'>`; a `wchar_t` is signed, so `L'\Uffffffff'` is `-1`),
                // typed a cast of that to its type (`(wchar_t)-1`).
                (Some(code), _) => {
                    if typed {
                        toks.push(Tok::Punct("(".into()));
                        toks.push(Tok::Word(wide.into()));
                        toks.push(Tok::Punct(")".into()));
                    }
                    let (bits, signed) = integer_width(wide).unwrap_or((32, false));
                    let value = wrap_to(i128::from(code), bits, signed);
                    if value < 0 {
                        toks.push(Tok::Punct("-".into()));
                    }
                    toks.push(Tok::Num(value.unsigned_abs().to_string()));
                }
                // Kept whole with its prefix: `u8'\x100'`.
                (None, _) => toks.push(Tok::Word(format!("{prefix}{raw}"))),
            }
        } else if (c == ':' || c == '&') && chars.get(i + 1) == Some(&c) {
            // `::`, and `&&` apart from `& &`.
            toks.push(Tok::Punct(format!("{c}{c}")));
            i += 2;
        } else {
            toks.push(Tok::Punct(c.to_string()));
            i += 1;
        }
    }
    // Builtin types, each run of their words spelled one way.
    let mut out: Vec<Tok> = Vec::new();
    let mut k = 0;
    while k < toks.len() {
        let run = toks[k..]
            .iter()
            .take_while(|t| BUILTIN.iter().any(|b| word(t, b)))
            .count();
        // `bool` stands alone; it never combines with the others.
        if run == 0 || (run == 1 && word(&toks[k], "bool")) {
            out.push(toks[k].clone());
            k += 1;
            continue;
        }
        let words: Vec<&str> = toks[k..k + run]
            .iter()
            .map(|t| match t {
                Tok::Word(w) => w.as_str(),
                _ => "",
            })
            .collect();
        let has = |w: &str| words.contains(&w);
        let longs = words.iter().filter(|w| **w == "long").count();
        let spelled = if has("char") {
            match (has("signed"), has("unsigned")) {
                (true, _) => "signed char".to_string(),
                (_, true) => "unsigned char".to_string(),
                _ => "char".to_string(),
            }
        } else if has("double") {
            match longs {
                0 => "double".to_string(),
                _ => "long double".to_string(),
            }
        } else if has("float") {
            "float".to_string()
        } else if has("__int128") {
            match has("unsigned") {
                true => "unsigned __int128".to_string(),
                false => "__int128".to_string(),
            }
        } else {
            let base = match (has("short"), longs) {
                (true, _) => "short",
                (_, 0) => "int",
                (_, 1) => "long",
                _ => "long long",
            };
            match has("unsigned") {
                true => format!("unsigned {base}"),
                false => base.to_string(),
            }
        };
        out.push(Tok::Word(spelled));
        k += run;
    }
    let toks = out;
    // A builtin cast of an integer literal template argument: the literal read in the
    // type's width and signedness, as C++ converts it (`(unsigned int)7` is `7`,
    // `(unsigned)-1` `4294967295`, `(short)65535` `-1`, #773), typed a cast to the type
    // of that (`(short)-1`, but `(int)7` is `7`), or for `char` the character
    // (`(char)97` is `'a'`, spelled `(char)97`), which stays apart from the integer `97`
    // (`A<'a'>` and `A<97>` are two classes of `template <auto V>`). A wide character
    // type's cast is an integer type's (`(wchar_t)511` is `511`), as its literals are.
    // Casts to `signed char`, `unsigned char` and `bool` stay, and so does a cast to a
    // type of no known width (`(double)1`) or of a value Petard cannot read.
    let builtin = |t: &Tok| match t {
        Tok::Word(w) => w.split(' ').all(|p| BUILTIN.contains(&p)),
        _ => false,
    };
    let castable = |t: &Tok| {
        builtin(t)
            || matches!(t, Tok::Word(w) if ["wchar_t", "char8_t", "char16_t", "char32_t"].contains(&w.as_str()))
    };
    let punct = |t: Option<&Tok>, p: &str| matches!(t, Some(Tok::Punct(x)) if x == p);
    let mut out: Vec<Tok> = Vec::new();
    let mut k = 0;
    while k < toks.len() {
        let opens_arg = out.is_empty() || punct(out.last(), "<") || punct(out.last(), ",");
        if opens_arg
            && punct(toks.get(k), "(")
            && toks.get(k + 1).is_some_and(castable)
            && punct(toks.get(k + 2), ")")
        {
            let int = |t: Option<&Tok>| matches!(t, Some(Tok::Num(n)) if !n.starts_with('\''));
            let literal = match (toks.get(k + 3), toks.get(k + 4)) {
                (t @ Some(Tok::Num(_)), _) if int(t) => Some(1),
                (Some(Tok::Punct(m)), t) if m == "-" && int(t) => Some(2),
                _ => None,
            };
            let ty = match &toks[k + 1] {
                Tok::Word(w) => w.as_str(),
                _ => "",
            };
            match (literal, ty) {
                (Some(_), "signed char" | "unsigned char" | "bool") | (None, _) => {}
                (Some(n), "char") => {
                    let digits: String = toks[k + 3..k + 3 + n]
                        .iter()
                        .map(|t| match t {
                            Tok::Num(d) | Tok::Punct(d) | Tok::Word(d) => d.as_str(),
                        })
                        .collect();
                    if let Ok(v) = digits.parse::<i64>() {
                        // A `char` is its low byte: `(char)-1` is `(char)255`.
                        out.extend(char_tokens(u32::from(v as u8)));
                        k += 3 + n;
                        continue;
                    }
                }
                (Some(n), _) => {
                    let digits: String = toks[k + 3..k + 3 + n]
                        .iter()
                        .map(|t| match t {
                            Tok::Num(d) | Tok::Punct(d) | Tok::Word(d) => d.as_str(),
                        })
                        .collect();
                    let read = integer_width(ty)
                        .and_then(|(bits, signed)| wrap_digits(&digits, bits, signed));
                    if let Some((negative, magnitude)) = read {
                        if typed && ty != "int" {
                            out.extend(toks[k..k + 3].iter().cloned());
                        }
                        if negative {
                            out.push(Tok::Punct("-".into()));
                        }
                        out.push(Tok::Num(magnitude.to_string()));
                        k += 3 + n;
                        continue;
                    }
                }
            }
        }
        out.push(toks[k].clone());
        k += 1;
    }
    let mut toks = out;
    // `const` / `volatile` before a type (at the start, or after `<`, `,` or `(`) move
    // after it: the builtin or (scoped, templated) class name that follows.
    let cv = |t: &Tok| word(t, "const") || word(t, "volatile");
    let mut k = 0;
    while k < toks.len() {
        let starts = k == 0
            || punct(toks.get(k - 1), "<")
            || punct(toks.get(k - 1), ",")
            || punct(toks.get(k - 1), "(");
        if !(starts && cv(&toks[k])) {
            k += 1;
            continue;
        }
        let quals_end = k + toks[k..].iter().take_while(|t| cv(t)).count();
        // The type named after the qualifiers.
        let mut end = quals_end;
        if toks.get(end).is_some_and(builtin) {
            end += 1;
        } else {
            if punct(toks.get(end), "::") {
                end += 1;
            }
            loop {
                if !matches!(toks.get(end), Some(t @ Tok::Word(_)) if !cv(t)) {
                    break;
                }
                end += 1;
                if punct(toks.get(end), "<") {
                    let mut depth = 0usize;
                    while let Some(t) = toks.get(end) {
                        if punct(Some(t), "<") {
                            depth += 1;
                        } else if punct(Some(t), ">") {
                            depth = depth.saturating_sub(1);
                        }
                        end += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                if punct(toks.get(end), "::") && matches!(toks.get(end + 1), Some(Tok::Word(_))) {
                    end += 1;
                    continue;
                }
                break;
            }
        }
        if end == quals_end {
            k = quals_end;
            continue;
        }
        let quals: Vec<Tok> = toks[k..quals_end].to_vec();
        let named: Vec<Tok> = toks[quals_end..end].to_vec();
        toks.splice(k..end, named.into_iter().chain(quals));
        k += 1;
    }
    // `const` before `volatile`, wherever they stand.
    let mut k = 0;
    while k < toks.len() {
        let run = toks[k..].iter().take_while(|t| cv(t)).count();
        toks[k..k + run].sort_by_key(|t| !word(t, "const"));
        k += run.max(1);
    }
    // Spelled out: a space only between two words.
    let mut s = String::new();
    let mut prev: Option<&Tok> = None;
    for t in &toks {
        let amp = |t: &Tok| matches!(t, Tok::Punct(p) if p.starts_with('&'));
        if (prev.is_some_and(is_word) && is_word(t)) || (prev.is_some_and(amp) && amp(t)) {
            s.push(' ');
        }
        s.push_str(match t {
            Tok::Word(w) | Tok::Num(w) | Tok::Punct(w) => w,
        });
        prev = Some(t);
    }
    s
}

/// An integer literal in decimal, without its suffix: `7U`, `0x7`, `07`, `0b111` and
/// `7ul` are `7`. `None` for anything else (a floating literal).
fn integer_literal(raw: &str) -> Option<String> {
    let body = raw.trim_end_matches(['u', 'U', 'l', 'L']);
    let body = body.replace('\'', "");
    let lower = body.to_ascii_lowercase();
    let value = if let Some(hex) = lower.strip_prefix("0x") {
        u128::from_str_radix(hex, 16).ok()?
    } else if let Some(bin) = lower.strip_prefix("0b") {
        u128::from_str_radix(bin, 2).ok()?
    } else if lower.len() > 1 && lower.starts_with('0') {
        u128::from_str_radix(&lower[1..], 8).ok()?
    } else {
        lower.parse::<u128>().ok()?
    };
    Some(value.to_string())
}

/// The largest code a character literal with this prefix holds: 0xff for a plain or
/// `u8` literal (a `char` or `char8_t`), 0xffff for `u` (`char16_t`), any 32-bit code
/// for `L` and `U`.
fn char_max(prefix: &str) -> u32 {
    match prefix {
        "u" => 0xffff,
        "L" | "U" => u32::MAX,
        _ => 0xff,
    }
}

/// The code of a character literal (`'a'` is 97, `'\n'` 10, `'\x41'` 65, `'\101'` 65,
/// `'A'` 65) whose type holds codes up to `max` ([`char_max`]); `None` for a literal of several
/// characters or an escape Petard does not read. A code the type does not hold is never
/// read as its low byte (#761): `'\x161'` and a signed `'\x+61'` are `None`, and so is
/// a one-byte literal of a character past ASCII (`'\u{663}'` is several bytes in UTF-8,
/// a multi-character `int`).
fn char_literal(raw: &str, max: u32) -> Option<u32> {
    let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
    let mut chars = inner.chars();
    let first = chars.next()?;
    if first != '\\' {
        let limit = if max <= 0xff { 0x7f } else { max };
        return (chars.next().is_none() && u32::from(first) <= limit).then_some(u32::from(first));
    }
    let rest: String = chars.collect();
    let simple = match rest.as_str() {
        "n" => Some(10),
        "t" => Some(9),
        "r" => Some(13),
        "a" => Some(7),
        "b" => Some(8),
        "f" => Some(12),
        "v" => Some(11),
        "\\" => Some(92),
        "'" => Some(39),
        "\"" => Some(34),
        "?" => Some(63),
        _ => None,
    };
    if simple.is_some() {
        return simple;
    }
    if let Some(hex) = rest.strip_prefix('x') {
        // Hex digits only (`from_str_radix` would take a sign), valued within the type.
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let digits = hex.trim_start_matches('0');
        if digits.len() > 8 {
            return None;
        }
        return u32::from_str_radix(if digits.is_empty() { "0" } else { digits }, 16)
            .ok()
            .filter(|v| *v <= max);
    }
    // A universal character name: `\u` and exactly 4 hex digits, `\U` and exactly 8
    // (#773). clang writes a wide code past 0xff so, whatever the code: `u'٣'`, a
    // surrogate `u'\ud800'`, `U'\U0010ffff'`, and `L'\Uffffffff'` for `(wchar_t)-1`, so
    // each is read as its code. In a one-byte literal only an ASCII code is one
    // character (`'a'` is `'a'`; `'٣'` is several bytes in UTF-8).
    let ucn = (rest.strip_prefix('u').map(|hex| (4, hex)))
        .or_else(|| rest.strip_prefix('U').map(|hex| (8, hex)));
    if let Some((len, hex)) = ucn {
        if hex.len() != len || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let limit = if max <= 0xff { 0x7f } else { max };
        return u32::from_str_radix(hex, 16).ok().filter(|v| *v <= limit);
    }
    // An octal escape has 1 to 3 digits; more make a literal of several characters
    // (`'\0101'` is the int 2097, not `'A'`), up to the type's largest code (`'\377'`,
    // a wide `L'\777'` 511). The one longer form read is gcc's for a negative `char`,
    // its sign-extended 32-bit value: `'\37777777600'` (-128) to `'\37777777777'` (-1),
    // whose low byte is the `char`.
    let octal = rest.bytes().all(|b| (b'0'..=b'7').contains(&b));
    let negative = rest.len() == 11
        && max <= 0xff
        && rest.starts_with("37777777")
        && matches!(rest.as_bytes()[8], b'6' | b'7');
    match (octal, rest.len()) {
        (true, 1..=3) => u32::from_str_radix(&rest, 8).ok().filter(|v| *v <= max),
        (true, 11) if negative => u64::from_str_radix(&rest, 8).ok().map(|v| v as u8 as u32),
        _ => None,
    }
}

/// The bytes `N` below the vptr where the vtable holds the offset of the virtual base that
/// `m` (a `DW_TAG_inheritance`) names: its `DW_AT_data_member_location` is the Itanium C++
/// ABI expression gcc and clang write for a virtual base, `DW_OP_dup; DW_OP_deref;
/// <constant N>; DW_OP_minus; DW_OP_deref; DW_OP_plus` (the object's address plus
/// `*(*addr - N)`). `None` for any other expression, which Petard does not evaluate.
fn vbase_slot(
    m: &gimli::DebuggingInformationEntry<Reader<'_>>,
    encoding: gimli::Encoding,
) -> Option<u64> {
    use gimli::Operation as Op;
    let mut ops = match m.attr_value(gimli::DW_AT_data_member_location)? {
        gimli::AttributeValue::Exprloc(expr) => expr.0,
        gimli::AttributeValue::Block(block) => block,
        _ => return None,
    };
    let mut parsed = Vec::new();
    while !ops.is_empty() && parsed.len() < 7 {
        parsed.push(Op::parse(&mut ops, encoding).ok()?);
    }
    if !ops.is_empty() {
        return None;
    }
    let word = |size: u8| size == encoding.address_size;
    match parsed.as_slice() {
        [Op::Pick { index: 0 }, Op::Deref {
            size: s1,
            space: false,
            ..
        }, n, Op::Minus, Op::Deref {
            size: s2,
            space: false,
            ..
        }, Op::Plus]
            if word(*s1) && word(*s2) =>
        {
            match *n {
                Op::UnsignedConstant { value } => Some(value),
                Op::SignedConstant { value } => u64::try_from(value).ok(),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The C++ name of the class DIE at `target` with the namespaces and classes around it
/// (`n1::B`, `(anonymous namespace)::B`), or `::A` at global scope; `None` for an
/// anonymous class. A definition outside its scope that names its declaration by
/// `DW_AT_specification` (gcc's DWARF 4 type units) takes the declaration's scopes.
fn qualified_name<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    target: gimli::UnitOffset,
) -> Option<String> {
    qualified_name_at(dwarf, unit, target, 0)
}

fn qualified_name_at<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    target: gimli::UnitOffset,
    hops: usize,
) -> Option<String> {
    let spec = unit
        .entry(target)
        .ok()?
        .attr_value(gimli::DW_AT_specification)
        .filter(|_| hops < 8)
        .and_then(|v| resolve_ref(dwarf, unit, v));
    match spec {
        Some((None, o)) => return qualified_name_at(dwarf, unit, o, hops + 1),
        Some((Some(other), o)) => return qualified_name_at(dwarf, &other, o, hops + 1),
        None => {}
    }
    qualified_from_path(scoped_path(dwarf, unit, target)?)
}

/// The name [`qualified_name`] gives the DIE at the end of `path`.
fn qualified_from_path(path: Vec<ScopeStep>) -> Option<String> {
    let steps: Vec<String> = path
        .into_iter()
        .filter(|(t, _)| *t != gimli::DW_TAG_compile_unit)
        .map(|(t, n)| match (t, n.is_empty()) {
            (gimli::DW_TAG_namespace, true) => "(anonymous namespace)".to_string(),
            _ => n,
        })
        .collect();
    if steps.last().is_none_or(|n| n.is_empty()) {
        return None;
    }
    Some(match steps.as_slice() {
        [only] => format!("::{only}"),
        _ => steps.join("::"),
    })
}

/// The struct/union DIE a type names once typedefs, qualifiers and type unit stubs are
/// followed (into other units and type units: the unit when not `unit`); `None` for
/// scalars, pointers, arrays and declarations without members.
fn aggregate_of<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    hops: usize,
) -> Option<(Option<gimli::Unit<Reader<'a>>>, gimli::UnitOffset)> {
    if hops > 8 {
        return None;
    }
    // Continues at `o` in `other` (or `unit`), keeping the unit the walk ends in.
    let follow = |other: Option<gimli::Unit<Reader<'a>>>, o| match other {
        None => aggregate_of(dwarf, unit, o, hops + 1),
        Some(other) => aggregate_of(dwarf, &other, o, hops + 1)
            .map(|(further, at)| (Some(further.unwrap_or(other)), at)),
    };
    if let Some((tu, to)) = signature_target(dwarf, unit, offset) {
        return follow(Some(tu), to);
    }
    let die = unit.entry(offset).ok()?;
    match die.tag() {
        gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type
            if die.attr_value(gimli::DW_AT_declaration).is_none() =>
        {
            Some((None, offset))
        }
        gimli::DW_TAG_typedef
        | gimli::DW_TAG_const_type
        | gimli::DW_TAG_volatile_type
        | gimli::DW_TAG_restrict_type
        | gimli::DW_TAG_atomic_type => {
            let (other, o) = resolve_ref(dwarf, unit, die.attr_value(gimli::DW_AT_type)?)?;
            follow(other, o)
        }
        _ => None,
    }
}

fn die_name(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Option<String> {
    let v = entry.attr_value(gimli::DW_AT_name)?;
    Some(
        dwarf
            .attr_string(unit, v)
            .ok()?
            .to_string_lossy()
            .into_owned(),
    )
}

/// The unit holding `.debug_info` offset `at`, for a `DW_FORM_ref_addr` reference that leaves
/// its own unit (gcc LTO puts concrete instances in an `<artificial>` unit whose origins and
/// types live in the per-file units).
fn unit_containing<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    at: gimli::DebugInfoOffset,
) -> Option<gimli::Unit<Reader<'a>>> {
    let mut headers = dwarf.units();
    while let Ok(Some(h)) = headers.next() {
        // `Some` only when `at` falls inside this unit.
        if at.to_unit_offset(&h).is_some() {
            return dwarf.unit(h).ok();
        }
    }
    None
}

/// Where a reference attribute points: an offset in `unit`, or in another unit (returned
/// loaded) when a `DW_FORM_ref_addr` leaves it.
fn resolve_ref<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    v: gimli::AttributeValue<Reader<'a>>,
) -> Option<(Option<gimli::Unit<Reader<'a>>>, gimli::UnitOffset)> {
    match v {
        gimli::AttributeValue::UnitRef(o) => Some((None, o)),
        gimli::AttributeValue::DebugInfoRef(o) => match o.to_unit_offset(&unit.header) {
            Some(local) => Some((None, local)),
            None => {
                let other = unit_containing(dwarf, o)?;
                let local = o.to_unit_offset(&other.header)?;
                Some((Some(other), local))
            }
        },
        // DW_FORM_ref_sig8: the type unit with that signature (-fdebug-types-section).
        gimli::AttributeValue::DebugTypesRef(sig) => {
            let (other, local) = type_unit(dwarf, sig)?;
            Some((Some(other), local))
        }
        _ => None,
    }
}

/// The type unit with signature `sig` (in `.debug_types` for DWARF 4, `.debug_info` for
/// DWARF 5) and the offset of its type DIE. Found through the [`TypeUnitIndex`] of the
/// DWARF being read, when it is read by [`with_identified_dwarf`].
fn type_unit<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    sig: gimli::DebugTypeSignature,
) -> Option<(gimli::Unit<Reader<'a>>, gimli::UnitOffset)> {
    if let Some(units) = OpenDwarf::type_units(dwarf)
        .as_ref()
        .and_then(|index| index.units.as_ref())
    {
        let at = units.get(&sig.0)?;
        let header = unit_header_at(dwarf, at.in_types, at.unit)?;
        return Some((dwarf.unit(header).ok()?, at.type_offset));
    }
    // Outside `with_identified_dwarf`, or too many type units to index.
    let found = |h: &gimli::UnitHeader<Reader<'a>>| match type_signature(h) {
        Some((s, o)) if s == sig => Some(o),
        _ => None,
    };
    let mut types = dwarf.type_units();
    while let Ok(Some(h)) = types.next() {
        if let Some(o) = found(&h) {
            return Some((dwarf.unit(h).ok()?, o));
        }
    }
    let mut units = dwarf.units();
    while let Ok(Some(h)) = units.next() {
        if let Some(o) = found(&h) {
            return Some((dwarf.unit(h).ok()?, o));
        }
    }
    None
}

/// Name, type and declaration line of a variable, parameter or function DIE.
#[derive(Debug, Default)]
struct OriginInfo {
    name: Option<String>,
    /// C name, byte size and scalar kind of the type.
    ty: Option<(String, Option<u64>, Option<ScalarKind>)>,
    /// Where the type DIE is (for [`dwarf_types::frame_variables_with_graphs`]).
    ty_die: Option<dwarf_types::TypeDie>,
    /// How the Itanium C++ ABI passes and returns the type (see [`call_passing`]); filled
    /// only with [`OriginMode::ReturnPassing`].
    ty_passing: CallPassing,
    decl_line: Option<u64>,
}

/// What [`origin_info_with`] reads about the type beyond its name, size and kind.
#[derive(Clone, Copy)]
enum OriginMode<'d> {
    /// A variable or parameter.
    Plain,
    /// A function's return type: an unresolved one is not taken for void.
    Return,
    /// [`OriginMode::Return`] plus its [`CallPassing`], which may look up the definitions
    /// of a declaration-only class: only `force_return` asks for it.
    ReturnPassing(&'d ClassDefinitions<'d>),
}

/// The type unit DIE a `DW_AT_signature` stub at `o` stands for.
fn signature_target<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    o: gimli::UnitOffset,
) -> Option<(gimli::Unit<Reader<'a>>, gimli::UnitOffset)> {
    let v = unit.entry(o).ok()?.attr_value(gimli::DW_AT_signature)?;
    match resolve_ref(dwarf, unit, v)? {
        (Some(other), to) => Some((other, to)),
        (None, _) => None,
    }
}

/// The [`OriginInfo`] of `entry`, filled from the DIE it is a concrete instance or definition
/// of where it lacks its own: an optimized out-of-line copy of an inlined function (or a
/// `.constprop` / `.isra` / `.part` clone) carries only `DW_AT_abstract_origin` plus its own
/// location, and its name, type and declaration line live on the abstract DIE. Follows
/// `DW_AT_abstract_origin` / `DW_AT_specification` a few hops, across units when a
/// `DW_FORM_ref_addr` leaves this one (gcc LTO); types resolve in the unit they are read in.
fn origin_info<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'a>>,
) -> OriginInfo {
    origin_info_with(dwarf, unit, entry, OriginMode::Plain)
}

/// [`origin_info`] with what `mode` adds for a function's return type.
fn origin_info_with<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'a>>,
    mode: OriginMode<'_>,
) -> OriginInfo {
    fn fill<'a>(
        info: &mut OriginInfo,
        dwarf: &gimli::Dwarf<Reader<'a>>,
        unit: &gimli::Unit<Reader<'a>>,
        die: &gimli::DebuggingInformationEntry<Reader<'a>>,
        mode: OriginMode<'_>,
    ) {
        let ret = !matches!(mode, OriginMode::Plain);
        if info.name.is_none() {
            info.name = die_name(dwarf, unit, die);
        }
        if info.ty.is_none() {
            if let Some(v) = die.attr_value(gimli::DW_AT_type) {
                info.ty = resolve_ref(dwarf, unit, v).map(|(other, o)| {
                    let u = other.as_ref().unwrap_or(unit);
                    info.ty_die = Some((in_types(u), u.header.offset().0, o.0));
                    let (n, s) = describe_type(dwarf, u, o, 0);
                    if let OriginMode::ReturnPassing(definitions) = mode {
                        info.ty_passing = call_passing(dwarf, u, o, definitions);
                    }
                    (n, s, scalar_kind(dwarf, u, o, 0))
                });
                // A return type that does not resolve is not void: it may be anything.
                if info.ty.is_none() && ret {
                    info.ty = Some(("<unresolved type>".into(), None, None));
                    info.ty_passing = unresolved();
                }
            }
        }
        if info.decl_line.is_none() {
            info.decl_line = die
                .attr_value(gimli::DW_AT_decl_line)
                .and_then(|v| v.udata_value());
        }
    }
    fn origin_of<'a>(
        e: &gimli::DebuggingInformationEntry<Reader<'a>>,
    ) -> Option<gimli::AttributeValue<Reader<'a>>> {
        e.attr_value(gimli::DW_AT_abstract_origin)
            .or_else(|| e.attr_value(gimli::DW_AT_specification))
    }
    let mut info = OriginInfo::default();
    fill(&mut info, dwarf, unit, entry, mode);
    let mut next = origin_of(entry);
    // The unit the last hop landed in, when it left `unit`.
    let mut held: Option<gimli::Unit<Reader<'a>>> = None;
    for _ in 0..4 {
        if info.name.is_some() && info.ty.is_some() && info.decl_line.is_some() {
            break;
        }
        let Some(v) = next.take() else { break };
        let Some((other, o)) = resolve_ref(dwarf, held.as_ref().unwrap_or(unit), v) else {
            break;
        };
        if other.is_some() {
            held = other;
        }
        let cur = held.as_ref().unwrap_or(unit);
        let Ok(die) = cur.entry(o) else { break };
        fill(&mut info, dwarf, cur, &die, mode);
        next = origin_of(&die);
    }
    info
}

/// How the Itanium C++ ABI passes and returns a type (#548, #552).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CallPassing {
    /// Trivial for the purposes of calls, or not a class at all: placed in registers or
    /// memory by its size and fields.
    #[default]
    Value,
    /// Non-trivial for the purposes of calls: passed and returned through a hidden pointer
    /// (sret) whatever its size. The string says why.
    Reference(String),
    /// The DWARF cannot tell (strict DWARF 4 has neither `DW_AT_calling_convention` nor
    /// `DW_AT_defaulted` / `DW_AT_deleted`). The string says what is unknown.
    Uncertain(String),
}

/// Facts about a whole unit that [`call_passing`] reads only when a class's own DIEs leave
/// it unsure, gathered once.
#[derive(Default)]
struct PassingFacts {
    scanned: bool,
    /// Declarations that some out-of-line definition names with `DW_AT_specification`.
    defined: std::collections::HashSet<gimli::UnitOffset>,
    /// Some DIE in the unit carries `DW_AT_defaulted`: the producer records it.
    has_defaulted: bool,
}

impl PassingFacts {
    fn scan(&mut self, unit: &gimli::Unit<Reader<'_>>) {
        if self.scanned {
            return;
        }
        self.scanned = true;
        let mut entries = unit.entries();
        while let Ok(Some(e)) = entries.next_dfs() {
            if let Some(gimli::AttributeValue::UnitRef(o)) =
                e.attr_value(gimli::DW_AT_specification)
            {
                self.defined.insert(o);
            }
            if e.attr_value(gimli::DW_AT_defaulted).is_some() {
                self.has_defaulted = true;
            }
        }
    }
}

/// What the DWARF says about a user-declared copy/move constructor or destructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpecialMember {
    /// `= delete`.
    Deleted,
    /// `= default` in the class: trivial when the bases and members are.
    DefaultedInClass,
    /// User-provided (or defaulted outside the class): non-trivial.
    Provided,
    /// No `DW_AT_defaulted` / `DW_AT_deleted` and no definition in the unit: any of the above.
    Unknown,
}

fn special_member(
    unit: &gimli::Unit<Reader<'_>>,
    e: &gimli::DebuggingInformationEntry<Reader<'_>>,
    facts: &mut PassingFacts,
) -> SpecialMember {
    let deleted = match e.attr_value(gimli::DW_AT_deleted) {
        Some(gimli::AttributeValue::Flag(f)) => f,
        Some(v) => v.udata_value().is_some_and(|n| n != 0),
        None => false,
    };
    if deleted {
        return SpecialMember::Deleted;
    }
    match e
        .attr_value(gimli::DW_AT_defaulted)
        .and_then(|v| v.udata_value())
    {
        Some(n) if n == u64::from(gimli::DW_DEFAULTED_in_class.0) => {
            return SpecialMember::DefaultedInClass
        }
        Some(n) if n == u64::from(gimli::DW_DEFAULTED_out_of_class.0) => {
            return SpecialMember::Provided
        }
        _ => {}
    }
    facts.scan(unit);
    // A compiled body means the compiler had to call it: a trivial copy/move constructor
    // or destructor is never emitted.
    if facts.defined.contains(&e.offset()) {
        return SpecialMember::Provided;
    }
    // DWARF 5 has DW_AT_defaulted / DW_AT_deleted, and a producer that wrote
    // DW_AT_defaulted anywhere in the unit writes it everywhere: then its absence means
    // user-provided.
    if unit.header.version() >= 5 || facts.has_defaulted {
        SpecialMember::Provided
    } else {
        SpecialMember::Unknown
    }
}

/// Most base / member levels [`call_passing`] follows before it gives up as uncertain.
const PASSING_DEPTH: usize = 32;
/// Most typedef, qualifier and array hops it follows to reach one class.
const PASSING_HOPS: usize = 64;
/// Most definitions of a declared-only class it classifies.
const PASSING_DEFINITIONS: usize = 8;

/// [`CallPassing`] of the type at `offset` (Itanium C++ ABI "non-trivial for the purposes
/// of calls"): a class whose copy constructor, move constructor or destructor is
/// non-trivial, or whose copy and move constructors are all deleted, goes through a hidden
/// pointer. A copy/move constructor or destructor is trivial when it is not user-provided,
/// the class has no virtual functions and no virtual bases, and the bases and members
/// have trivial ones too. The compiler's `DW_AT_calling_convention` decides when present;
/// otherwise the class's members, bases and special members are read from the DWARF.
/// Anything that cannot be read or resolved makes the answer [`CallPassing::Uncertain`],
/// never `Value`.
fn call_passing<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    definitions: &ClassDefinitions<'_>,
) -> CallPassing {
    call_passing_in(
        dwarf,
        unit,
        offset,
        0,
        &mut PassingFacts::default(),
        definitions,
    )
}

/// What a typedef / qualifier / array hop leads to.
enum PassingStep<'a> {
    Done(CallPassing),
    Class,
    Next(Option<Box<gimli::Unit<Reader<'a>>>>, gimli::UnitOffset),
}

fn unresolved() -> CallPassing {
    CallPassing::Uncertain(
        "a type reference could not be resolved (a type unit or another unit Petard could \
         not read)"
            .into(),
    )
}

fn call_passing_in<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    depth: usize,
    facts: &mut PassingFacts,
    definitions: &ClassDefinitions<'_>,
) -> CallPassing {
    use CallPassing::{Uncertain, Value};
    if depth > PASSING_DEPTH {
        return Uncertain(format!(
            "its bases and members nest more than {PASSING_DEPTH} levels deep"
        ));
    }
    // Typedefs, qualifiers and arrays do not count as levels; they may leave the unit.
    let mut held: Option<gimli::Unit<Reader<'a>>> = None;
    let mut at = offset;
    let mut hops = 0;
    loop {
        let step = {
            let cur = held.as_ref().unwrap_or(unit);
            match cur.entry(at) {
                Err(_) => PassingStep::Done(Uncertain("a type DIE is unreadable".into())),
                Ok(die) => match die.tag() {
                    gimli::DW_TAG_typedef
                    | gimli::DW_TAG_const_type
                    | gimli::DW_TAG_volatile_type
                    | gimli::DW_TAG_restrict_type
                    | gimli::DW_TAG_atomic_type
                    | gimli::DW_TAG_array_type => match die.attr_value(gimli::DW_AT_type) {
                        // `const void` and the like.
                        None => PassingStep::Done(Value),
                        Some(v) => match resolve_ref(dwarf, cur, v) {
                            None => PassingStep::Done(unresolved()),
                            Some((other, o)) => PassingStep::Next(other.map(Box::new), o),
                        },
                    },
                    gimli::DW_TAG_structure_type
                    | gimli::DW_TAG_class_type
                    | gimli::DW_TAG_union_type => PassingStep::Class,
                    _ => PassingStep::Done(Value),
                },
            }
        };
        match step {
            PassingStep::Done(p) => return p,
            PassingStep::Class => break,
            PassingStep::Next(other, o) => {
                hops += 1;
                if hops > PASSING_HOPS {
                    return Uncertain(format!("more than {PASSING_HOPS} typedef hops"));
                }
                if other.is_some() {
                    held = other.map(|u| *u);
                }
                at = o;
            }
        }
    }
    match &held {
        Some(other) => class_passing(
            dwarf,
            other,
            at,
            depth,
            &mut PassingFacts::default(),
            definitions,
        ),
        None => class_passing(dwarf, unit, at, depth, facts, definitions),
    }
}

/// [`call_passing_in`] of the struct, class or union DIE at `offset`.
fn class_passing<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    depth: usize,
    facts: &mut PassingFacts,
    definitions: &ClassDefinitions<'_>,
) -> CallPassing {
    use CallPassing::{Reference, Uncertain, Value};
    let Ok(die) = unit.entry(offset) else {
        return Uncertain("a type DIE is unreadable".into());
    };
    let class_name = die_name(dwarf, unit, &die);
    let class = class_name.clone().unwrap_or_else(|| "<anon>".into());
    // A stub standing for a type unit (DW_AT_signature; gcc writes it with or without
    // DW_AT_declaration).
    if let Some(v) = die.attr_value(gimli::DW_AT_signature) {
        return match resolve_ref(dwarf, unit, v) {
            None => unresolved(),
            Some((Some(other), o)) => call_passing_in(
                dwarf,
                &other,
                o,
                depth + 1,
                &mut PassingFacts::default(),
                definitions,
            ),
            Some((None, o)) if o != offset => {
                call_passing_in(dwarf, unit, o, depth + 1, facts, definitions)
            }
            Some((None, _)) => unresolved(),
        };
    }
    // Only declared here: the definition is in another unit (clang's limited debug info).
    if die.attr_value(gimli::DW_AT_declaration).is_some() {
        return declared_class_passing(dwarf, unit, offset, &class, depth, definitions);
    }
    if let Some(v) = die.attr_value(gimli::DW_AT_calling_convention) {
        let cc = match v {
            gimli::AttributeValue::CallingConvention(cc) => Some(cc.0),
            v => v.udata_value().and_then(|n| u8::try_from(n).ok()),
        };
        if cc == Some(gimli::DW_CC_pass_by_reference.0) {
            return Reference(format!(
                "the compiler marks {class} DW_CC_pass_by_reference"
            ));
        }
        if cc == Some(gimli::DW_CC_pass_by_value.0) {
            return Value;
        }
    }
    let base = |n: &str| n.split('<').next().unwrap_or(n).trim().to_string();
    let Ok(mut tree) = unit.entries_tree(Some(offset)) else {
        return Uncertain(format!("the DWARF of {class} is unreadable"));
    };
    let Ok(root) = tree.root() else {
        return Uncertain(format!("the DWARF of {class} is unreadable"));
    };
    let typed = |e: &gimli::DebuggingInformationEntry<Reader<'a>>, facts: &mut PassingFacts| match e
        .attr_value(gimli::DW_AT_type)
    {
        None => Uncertain(format!("a base or member of {class} has no type")),
        Some(v) => match resolve_ref(dwarf, unit, v) {
            None => unresolved(),
            Some((None, o)) => call_passing_in(dwarf, unit, o, depth + 1, facts, definitions),
            Some((Some(other), o)) => call_passing_in(
                dwarf,
                &other,
                o,
                depth + 1,
                &mut PassingFacts::default(),
                definitions,
            ),
        },
    };
    let virtual_attr = |e: &gimli::DebuggingInformationEntry<Reader<'_>>| match e
        .attr_value(gimli::DW_AT_virtuality)
    {
        Some(gimli::AttributeValue::Virtuality(v)) => v != gimli::DW_VIRTUALITY_none,
        Some(v) => v.udata_value().is_some_and(|n| n != 0),
        None => false,
    };
    // The first uncertainty seen, reported when nothing makes it certainly by reference.
    let mut unsure: Option<String> = None;
    // User-declared copy/move constructors, and a user-declared move assignment.
    let mut ctors: Vec<SpecialMember> = Vec::new();
    let mut move_assign = false;
    let mut children = root.children();
    while let Ok(Some(child)) = children.next() {
        let owned = child.entry().clone();
        let e = &owned;
        match e.tag() {
            gimli::DW_TAG_inheritance => {
                if virtual_attr(e) {
                    return Reference(format!("{class} is dynamic (a virtual base)"));
                }
                match typed(e, facts) {
                    Value => {}
                    Reference(why) => return Reference(why),
                    Uncertain(why) => {
                        unsure.get_or_insert(why);
                    }
                }
            }
            // Static data members are declarations (DWARF 4) or variables (DWARF 5).
            gimli::DW_TAG_member if e.attr_value(gimli::DW_AT_declaration).is_none() => {
                // gcc's `_vptr.C`, clang's `_vptr$C`.
                let vptr = die_name(dwarf, unit, e).is_some_and(|n| n.starts_with("_vptr"));
                if vptr {
                    return Reference(format!("{class} is dynamic (a vtable pointer)"));
                }
                match typed(e, facts) {
                    Value => {}
                    Reference(why) => return Reference(why),
                    Uncertain(why) => {
                        unsure.get_or_insert(why);
                    }
                }
            }
            gimli::DW_TAG_subprogram => {
                if virtual_attr(e) {
                    return Reference(format!("{class} is dynamic (a virtual function)"));
                }
                // Implicit members are trivial exactly when the bases and members are.
                if e.attr_value(gimli::DW_AT_artificial).is_some() {
                    continue;
                }
                let Some(name) = die_name(dwarf, unit, e) else {
                    continue;
                };
                if name.starts_with('~') {
                    match special_member(unit, e, facts) {
                        SpecialMember::Provided => {
                            return Reference(format!("{class} has a user-provided destructor"))
                        }
                        SpecialMember::Unknown => {
                            unsure.get_or_insert(format!(
                                "{class} declares a destructor that the DWARF does not mark \
                                 = default or user-provided"
                            ));
                        }
                        SpecialMember::Deleted | SpecialMember::DefaultedInClass => {}
                    }
                    continue;
                }
                let is_ctor = class_name
                    .as_deref()
                    .is_some_and(|c| base(c) == base(&name));
                let is_assign = name == "operator=";
                if !is_ctor && !is_assign {
                    continue;
                }
                match ref_param(unit, child, offset) {
                    RefParam::No => {}
                    RefParam::Unsure if is_ctor => {
                        unsure.get_or_insert(format!(
                            "{class} declares a constructor taking a {class} reference whose \
                             other parameters may have no default: it may be a copy or move \
                             constructor"
                        ));
                    }
                    RefParam::Unsure => {}
                    RefParam::Yes(_) if is_ctor => {
                        let m = special_member(unit, e, facts);
                        if m == SpecialMember::Provided {
                            return Reference(format!(
                                "{class} has a user-provided copy or move constructor"
                            ));
                        }
                        ctors.push(m);
                    }
                    RefParam::Yes(rvalue) => move_assign |= rvalue,
                }
            }
            _ => {}
        }
    }
    // A user-declared copy or move constructor suppresses the implicit ones (or defines
    // them as deleted): the non-deleted ones are among those declared. Without any, a
    // user-declared move assignment makes the implicit copy constructor deleted and
    // suppresses the implicit move constructor.
    if ctors.is_empty() {
        if move_assign {
            return Reference(format!(
                "{class} declares a move assignment but no copy or move constructor, so its \
                 copy and move constructors are deleted"
            ));
        }
    } else if ctors.iter().all(|&m| m == SpecialMember::Deleted) {
        return Reference(format!(
            "{class}'s copy and move constructors are all deleted"
        ));
    } else if ctors.contains(&SpecialMember::Unknown) {
        unsure.get_or_insert(format!(
            "{class} declares a copy or move constructor that the DWARF does not mark \
             = default, = delete or user-provided"
        ));
    }
    match unsure {
        Some(why) => Uncertain(why),
        None => Value,
    }
}

/// [`CallPassing`] of a class only declared at `offset` (clang's limited debug info emits
/// the definition only in the unit that defines its key function or constructors): the
/// definitions elsewhere in the DWARF with the same scoped name, when they all agree.
fn declared_class_passing<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    offset: gimli::UnitOffset,
    class: &str,
    depth: usize,
    definitions: &ClassDefinitions<'_>,
) -> CallPassing {
    let only_declared = || {
        CallPassing::Uncertain(format!(
            "{class} is only declared here and no single definition of it was found"
        ))
    };
    let Some(path) = scoped_path(dwarf, unit, offset) else {
        return only_declared();
    };
    let found = definitions.find(dwarf, &path);
    if found.iter().map(|(_, at)| at.len()).sum::<usize>() > PASSING_DEFINITIONS {
        return only_declared();
    }
    let mut verdicts: Vec<CallPassing> = Vec::new();
    for (other, at) in &found {
        for &o in at {
            verdicts.push(class_passing(
                dwarf,
                other,
                o,
                depth + 1,
                &mut PassingFacts::default(),
                definitions,
            ));
        }
    }
    let Some(first) = verdicts.first() else {
        return only_declared();
    };
    let same = verdicts
        .iter()
        .all(|v| std::mem::discriminant(v) == std::mem::discriminant(first));
    if same {
        first.clone()
    } else {
        CallPassing::Uncertain(format!("the definitions of {class} disagree"))
    }
}

/// One scope step of a type's name: the DIE tag and its name (empty when anonymous).
type ScopeStep = (gimli::DwTag, String);

/// Walk `unit` depth first with the scope path of each DIE (the tags and names of its
/// ancestors and itself), calling `visit` until it returns `false`.
fn walk_scopes<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    mut visit: impl FnMut(&gimli::DebuggingInformationEntry<Reader<'a>>, &[ScopeStep]) -> bool,
) {
    let mut stack: Vec<ScopeStep> = Vec::new();
    let mut entries = unit.entries();
    while let Ok(Some(e)) = entries.next_dfs() {
        let Ok(d) = usize::try_from(e.depth()) else {
            continue;
        };
        stack.truncate(d);
        // The unit DIE itself is not part of a type's scope.
        let step = if e.tag() == gimli::DW_TAG_compile_unit
            || e.tag() == gimli::DW_TAG_type_unit
            || e.tag() == gimli::DW_TAG_partial_unit
        {
            (gimli::DW_TAG_compile_unit, String::new())
        } else {
            // A nameless type unit stub (clang nests a class's members in a stub of the
            // class around them) is named as the class it stands for.
            let name = die_name(dwarf, unit, e).or_else(|| {
                let sig = e.attr_value(gimli::DW_AT_signature)?;
                let named = signature_target(dwarf, unit, e.offset())
                    .and_then(|(tu, to)| die_name(dwarf, &tu, &tu.entry(to).ok()?));
                Some(named.unwrap_or_else(|| match sig {
                    gimli::AttributeValue::DebugTypesRef(s) => unresolved_stub_name(s.0),
                    _ => unresolved_stub_name(0),
                }))
            });
            (e.tag(), name.unwrap_or_default())
        };
        stack.push(step);
        if !visit(e, &stack) {
            return;
        }
    }
}

/// The scope step of a type unit stub whose type unit is not in the file: marked so that
/// it never reads as a real name (nor as an empty one, which would list `std::::X`).
fn unresolved_stub_name(sig: u64) -> String {
    format!("<type unit {sig:#x} not found>")
}

/// Whether two scope paths name the same type: the same names, and namespaces against
/// namespaces (struct / class / union count as one kind; the unit step is skipped).
fn same_scope(a: &[ScopeStep], b: &[ScopeStep]) -> bool {
    let strip = |p: &[ScopeStep]| -> Vec<(gimli::DwTag, String)> {
        p.iter()
            .filter(|(t, _)| *t != gimli::DW_TAG_compile_unit)
            .map(|(t, n)| (scope_kind(*t), n.clone()))
            .collect()
    };
    let (a, b) = (strip(a), strip(b));
    // An anonymous class has no name to match by.
    a == b && a.last().is_some_and(|(_, n)| !n.is_empty())
}

/// The scope path of the DIE at `target`.
fn scoped_path<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    target: gimli::UnitOffset,
) -> Option<Vec<ScopeStep>> {
    let mut found = None;
    walk_scopes(dwarf, unit, |e, path| {
        if e.offset() == target {
            found = Some(path.to_vec());
            return false;
        }
        true
    });
    found
}

/// Struct, class and union definitions (not declarations) in `unit` with scope path
/// `path`.
fn definitions_at<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    path: &[ScopeStep],
) -> Vec<gimli::UnitOffset> {
    let mut out = Vec::new();
    walk_scopes(dwarf, unit, |e, p| {
        if is_class_definition(e) && same_scope(p, path) {
            out.push(e.offset());
        }
        out.len() <= PASSING_DEFINITIONS
    });
    out
}

fn is_class_definition(e: &gimli::DebuggingInformationEntry<Reader<'_>>) -> bool {
    matches!(
        e.tag(),
        gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type
    ) && e.attr_value(gimli::DW_AT_declaration).is_none()
}

/// Struct, class and union count as one kind of scope.
fn scope_kind(t: gimli::DwTag) -> gimli::DwTag {
    match t {
        gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type => {
            gimli::DW_TAG_structure_type
        }
        t => t,
    }
}

/// Hash of the scope path that extends `parent` by one step, matching [`same_scope`].
fn scope_step_hash(parent: u64, tag: gimli::DwTag, name: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parent.hash(&mut h);
    scope_kind(tag).0.hash(&mut h);
    name.hash(&mut h);
    h.finish()
}

/// [`scope_step_hash`] of a whole path; the unit step is skipped as in [`same_scope`].
fn scope_hash(path: &[ScopeStep]) -> u64 {
    path.iter()
        .filter(|(t, _)| *t != gimli::DW_TAG_compile_unit)
        .fold(0, |h, (t, n)| scope_step_hash(h, *t, n))
}

/// The units holding the definitions of a class, with the offsets of those definitions.
type FoundDefinitions<'a> = Vec<(gimli::Unit<Reader<'a>>, Vec<gimli::UnitOffset>)>;

/// The first definitions (up to one past [`PASSING_DEFINITIONS`]) of the class with scope
/// path `path`, in unit order: `.debug_info` units, then `.debug_types` units.
fn walk_definitions<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    path: &[ScopeStep],
) -> FoundDefinitions<'a> {
    let mut found: FoundDefinitions<'a> = Vec::new();
    let mut count = 0;
    let mut headers = dwarf.units();
    let mut type_headers = dwarf.type_units();
    while count <= PASSING_DEFINITIONS {
        let header = match headers.next() {
            Ok(Some(h)) => h,
            _ => match type_headers.next() {
                Ok(Some(h)) => h,
                _ => break,
            },
        };
        let Ok(other) = dwarf.unit(header) else {
            continue;
        };
        let mut at = definitions_at(dwarf, &other, path);
        at.truncate(PASSING_DEFINITIONS + 1 - count);
        if !at.is_empty() {
            count += at.len();
            found.push((other, at));
        }
    }
    found
}

/// Identity of the bytes of an ELF file, for what is derived from its DWARF and kept
/// between calls: a rebuilt, replaced or rewritten file has another inode, size, mtime,
/// ctime or build-id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DwarfFileId {
    path: String,
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    build_id: Option<Vec<u8>>,
}

impl DwarfFileId {
    fn new(path: &str, meta: &fs::Metadata, build_id: Option<&[u8]>) -> Self {
        Self {
            path: path.to_string(),
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            build_id: build_id.map(<[u8]>::to_vec),
        }
    }
}

/// One indexed class definition: the hash of its scope path, its unit (offset in
/// `.debug_types` when `in_types`, else `.debug_info`) and its DIE offset in that unit.
#[derive(Debug, Clone, Copy)]
struct IndexedDefinition {
    scope: u64,
    in_types: bool,
    unit: usize,
    die: gimli::UnitOffset,
}

/// Every named struct, class and union definition of one file by scope path, so a
/// declaration-only class (clang's limited debug info) finds its definitions without
/// walking every unit on each `force_return`.
struct DefinitionIndex {
    /// Sorted by scope hash, in unit order within one hash; at most [`INDEX_BUCKET`] per
    /// hash. `None` when the file has more than [`MAX_INDEXED_DEFINITIONS`].
    definitions: Option<Vec<IndexedDefinition>>,
}

/// Most definitions kept per scope hash: one past what [`declared_class_passing`] reads,
/// plus one more so a full bucket shows that some were dropped.
const INDEX_BUCKET: usize = PASSING_DEFINITIONS + 2;
/// Most definitions one index holds while it is built (32 bytes each).
const MAX_INDEXED_DEFINITIONS: usize = 1 << 20;
/// Most files whose index is kept; the least recently used goes first.
const MAX_INDEXED_FILES: usize = 4;

static DEFINITION_INDEXES: FileCache<DefinitionIndex> = FileCache::new();

impl DefinitionIndex {
    fn build(dwarf: &gimli::Dwarf<Reader<'_>>) -> Self {
        let mut all: Vec<IndexedDefinition> = Vec::new();
        let mut headers = dwarf.units();
        let mut type_headers = dwarf.type_units();
        loop {
            let (header, in_types) = match headers.next() {
                Ok(Some(h)) => (h, false),
                _ => match type_headers.next() {
                    Ok(Some(h)) => (h, true),
                    _ => break,
                },
            };
            let unit_at = header.offset().0;
            let Ok(unit) = dwarf.unit(header) else {
                continue;
            };
            // Scope hash after each depth; DIEs without children are never a scope.
            let mut scopes: Vec<u64> = Vec::new();
            let mut entries = unit.entries();
            while let Ok(Some(e)) = entries.next_dfs() {
                let Ok(d) = usize::try_from(e.depth()) else {
                    continue;
                };
                scopes.truncate(d);
                let parent = scopes.last().copied().unwrap_or(0);
                let class = is_class_definition(e);
                let unit_die = matches!(
                    e.tag(),
                    gimli::DW_TAG_compile_unit
                        | gimli::DW_TAG_type_unit
                        | gimli::DW_TAG_partial_unit
                );
                let mut scope = parent;
                if !unit_die && (class || e.has_children()) {
                    let name = e
                        .attr_value(gimli::DW_AT_name)
                        .and_then(|v| dwarf.attr_string(&unit, v).ok())
                        .map(|s| s.to_string_lossy())
                        .unwrap_or_default();
                    scope = scope_step_hash(parent, e.tag(), &name);
                    if class && !name.is_empty() {
                        if all.len() >= MAX_INDEXED_DEFINITIONS {
                            return Self { definitions: None };
                        }
                        all.push(IndexedDefinition {
                            scope,
                            in_types,
                            unit: unit_at,
                            die: e.offset(),
                        });
                    }
                }
                scopes.push(scope);
            }
        }
        all.sort_by_key(|d| d.scope);
        let mut definitions: Vec<IndexedDefinition> = Vec::with_capacity(all.len());
        for d in all {
            let kept = definitions
                .iter()
                .rev()
                .take_while(|k| k.scope == d.scope)
                .count();
            if kept < INDEX_BUCKET {
                definitions.push(d);
            }
        }
        definitions.shrink_to_fit();
        Self {
            definitions: Some(definitions),
        }
    }

    /// The index of the file `file`, built from `dwarf` (its DWARF) when not cached.
    fn of(file: &DwarfFileId, dwarf: &gimli::Dwarf<Reader<'_>>) -> Arc<Self> {
        DEFINITION_INDEXES.get_or_build(file, || Self::build(dwarf))
    }

    /// What [`walk_definitions`] finds, read through the index: each candidate is checked
    /// against `path` itself. `None` when the index cannot answer (too many definitions to
    /// index, or a full bucket that may have dropped some).
    fn find<'a>(
        &self,
        dwarf: &gimli::Dwarf<Reader<'a>>,
        path: &[ScopeStep],
    ) -> Option<FoundDefinitions<'a>> {
        let definitions = self.definitions.as_ref()?;
        let scope = scope_hash(path);
        let start = definitions.partition_point(|d| d.scope < scope);
        let bucket: Vec<&IndexedDefinition> = definitions[start..]
            .iter()
            .take_while(|d| d.scope == scope)
            .collect();
        let mut found: FoundDefinitions<'a> = Vec::new();
        let mut count = 0;
        for d in &bucket {
            if count > PASSING_DEFINITIONS {
                break;
            }
            let same_unit = found
                .last()
                .is_some_and(|(u, _)| u.header.offset().0 == d.unit && in_types(u) == d.in_types);
            if !same_unit {
                found.push((unit_at(dwarf, d.in_types, d.unit)?, Vec::new()));
            }
            let Some((unit, at)) = found.last_mut() else {
                continue;
            };
            let matches = scoped_path(dwarf, unit, d.die).is_some_and(|p| same_scope(&p, path));
            if matches {
                at.push(d.die);
                count += 1;
            }
        }
        found.retain(|(_, at)| !at.is_empty());
        if bucket.len() >= INDEX_BUCKET && count <= PASSING_DEFINITIONS {
            return None;
        }
        Some(found)
    }
}

fn in_types(unit: &gimli::Unit<Reader<'_>>) -> bool {
    unit.header.section() == gimli::SectionId::DebugTypes
}

/// The unit at `offset` of `.debug_types` (`in_types`) or `.debug_info`.
fn unit_at<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    in_types: bool,
    offset: usize,
) -> Option<gimli::Unit<Reader<'a>>> {
    dwarf.unit(unit_header_at(dwarf, in_types, offset)?).ok()
}

/// The header of the unit at `offset` of `.debug_types` (`in_types`) or `.debug_info`.
fn unit_header_at<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    in_types: bool,
    offset: usize,
) -> Option<gimli::UnitHeader<Reader<'a>>> {
    if !in_types {
        return dwarf.unit_header(gimli::DebugInfoOffset(offset)).ok();
    }
    // gimli reads `.debug_types` headers only in order: read this one from a section that
    // starts at it, then give it back its offset in the real section.
    let mut rest = *gimli::Section::reader(&dwarf.debug_types);
    gimli::Reader::skip(&mut rest, offset).ok()?;
    let h = gimli::DebugTypes::from(rest).units().next().ok()??;
    let entries = h.range_from(h.root_offset()..).ok()?;
    Some(gimli::UnitHeader::new(
        h.encoding(),
        h.unit_length(),
        h.type_(),
        h.debug_abbrev_offset(),
        gimli::SectionId::DebugTypes,
        gimli::UnitSectionOffset(offset),
        entries,
    ))
}

/// What is derived from the DWARF of a few files and kept between calls, by file
/// identity: the least recently used file goes first, and a file rebuilt or replaced at
/// the same path drops what was derived from the old one.
struct FileCache<T> {
    entries: Mutex<Vec<(DwarfFileId, Arc<T>)>>,
    /// Entries dropped to make room, so a test can tell a rebuild after one from a miss.
    evictions: AtomicUsize,
    capacity: usize,
    /// Files being built now, with the building thread: a concurrent caller for the same
    /// file waits for that build instead of making its own (#875).
    building: Mutex<Vec<(DwarfFileId, std::thread::ThreadId)>>,
    built: std::sync::Condvar,
}

/// Takes `file` out of [`FileCache::building`] when its build ends, also by a panic, and
/// wakes the callers waiting for it.
struct BuildingGuard<'a> {
    building: &'a Mutex<Vec<(DwarfFileId, std::thread::ThreadId)>>,
    built: &'a std::sync::Condvar,
    file: &'a DwarfFileId,
}

impl Drop for BuildingGuard<'_> {
    fn drop(&mut self) {
        lock(self.building).retain(|(f, _)| f != self.file);
        self.built.notify_all();
    }
}

impl<T> FileCache<T> {
    const fn new() -> Self {
        Self::with_capacity(MAX_INDEXED_FILES)
    }

    const fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            evictions: AtomicUsize::new(0),
            capacity,
            building: Mutex::new(Vec::new()),
            built: std::sync::Condvar::new(),
        }
    }

    /// What is kept for `file`, made by `build` (from that file's bytes) when missing.
    fn get_or_build(&self, file: &DwarfFileId, build: impl FnOnce() -> T) -> Arc<T> {
        self.get_checked_or_build(file, |_| true, build)
    }

    /// [`Self::get_or_build`] that also builds again when what is kept for `file` is no
    /// longer `current`: it depends on more than the file's own bytes (#433).
    ///
    /// One build per file at a time (#875): a caller that finds `file` being built by
    /// another thread waits for it and takes what it built (if still `current`), so
    /// concurrent calls do not each build the same index.
    fn get_checked_or_build(
        &self,
        file: &DwarfFileId,
        current: impl Fn(&T) -> bool,
        build: impl FnOnce() -> T,
    ) -> Arc<T> {
        let me = std::thread::current().id();
        let _guard = loop {
            if let Some(kept) = self.kept(file).filter(|k| current(k)) {
                return kept;
            }
            let mut building = lock(&self.building);
            match building.iter().find(|(f, _)| f == file) {
                // A build of this file further up this thread's own stack: build here
                // too rather than wait for itself.
                Some((_, by)) if *by == me => break None,
                Some(_) => {
                    // Woken when that build ends; then look again.
                    drop(
                        self.built
                            .wait(building)
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                }
                None => {
                    building.push((file.clone(), me));
                    break Some(BuildingGuard {
                        building: &self.building,
                        built: &self.built,
                        file,
                    });
                }
            }
        };
        let built = Arc::new(build());
        self.adopt(file, built.clone());
        built
    }

    /// Keeps `built` for `file`, in place of anything kept for its path.
    fn adopt(&self, file: &DwarfFileId, built: Arc<T>) {
        let mut entries = lock(&self.entries);
        entries.retain(|(f, _)| f.path != file.path);
        while entries.len() >= self.capacity {
            entries.remove(0);
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
        entries.push((file.clone(), built));
    }

    /// Whether something is kept for `file`.
    fn contains(&self, file: &DwarfFileId) -> bool {
        lock(&self.entries).iter().any(|(f, _)| f == file)
    }

    /// What is kept for `file`, made the most recently used.
    fn kept(&self, file: &DwarfFileId) -> Option<Arc<T>> {
        let mut entries = lock(&self.entries);
        entries.iter().position(|(f, _)| f == file).map(|i| {
            let entry = entries.remove(i);
            let kept = entry.1.clone();
            entries.push(entry);
            kept
        })
    }

    #[cfg(test)]
    fn of_path(&self, path: &str) -> Vec<(DwarfFileId, Arc<T>)> {
        lock(&self.entries)
            .iter()
            .filter(|(f, _)| f.path == path)
            .cloned()
            .collect()
    }
}

/// Where one type unit is: its unit (offset in `.debug_types` when `in_types`, else
/// `.debug_info`) and the offset of its type DIE in that unit.
#[derive(Debug, Clone, Copy)]
struct TypeUnitAt {
    in_types: bool,
    unit: usize,
    type_offset: gimli::UnitOffset,
}

/// The type units of one file by signature, so each `DW_FORM_ref_sig8` or
/// `DW_AT_signature` reference finds its unit without reading every unit header (#629).
struct TypeUnitIndex {
    /// The first unit with each signature, in the order [`type_unit`] reads the headers.
    /// `None` when the file has more than [`MAX_INDEXED_TYPE_UNITS`].
    units: Option<HashMap<u64, TypeUnitAt>>,
}

/// Most type units one index holds (about 40 bytes each).
const MAX_INDEXED_TYPE_UNITS: usize = 1 << 20;

static TYPE_UNIT_INDEXES: FileCache<TypeUnitIndex> = FileCache::new();

/// The signature and type DIE offset of a type unit header.
fn type_signature(
    h: &gimli::UnitHeader<Reader<'_>>,
) -> Option<(gimli::DebugTypeSignature, gimli::UnitOffset)> {
    match h.type_() {
        gimli::UnitType::Type {
            type_signature,
            type_offset,
        }
        | gimli::UnitType::SplitType {
            type_signature,
            type_offset,
        } => Some((type_signature, type_offset)),
        _ => None,
    }
}

impl TypeUnitIndex {
    /// Reads every unit header once: `.debug_types` (DWARF 4), then `.debug_info`
    /// (DWARF 5 type units), as [`type_unit`] searches them.
    fn build(dwarf: &gimli::Dwarf<Reader<'_>>) -> Self {
        let mut units = HashMap::new();
        let mut add = |h: &gimli::UnitHeader<Reader<'_>>, in_types: bool| {
            let Some((sig, type_offset)) = type_signature(h) else {
                return true;
            };
            if units.len() >= MAX_INDEXED_TYPE_UNITS {
                return false;
            }
            units.entry(sig.0).or_insert(TypeUnitAt {
                in_types,
                unit: h.offset().0,
                type_offset,
            });
            true
        };
        let mut types = dwarf.type_units();
        while let Ok(Some(h)) = types.next() {
            if !add(&h, true) {
                return Self { units: None };
            }
        }
        let mut infos = dwarf.units();
        while let Ok(Some(h)) = infos.next() {
            if !add(&h, false) {
                return Self { units: None };
            }
        }
        Self { units: Some(units) }
    }
}

/// A DWARF that [`with_identified_dwarf`] is running a lookup over on this thread, so the
/// type unit references followed deep inside the lookup share one [`TypeUnitIndex`] (the
/// file's cached one when its bytes have a known identity) without every function on the
/// way passing it down.
struct OpenDwarf {
    /// Address of the `gimli::Dwarf`, which stays put while the lookup runs.
    at: usize,
    file: Option<DwarfFileId>,
    type_units: Option<Arc<TypeUnitIndex>>,
    type_names: Option<Arc<TypeNameIndex>>,
    /// The dwz alt file the DWARF names (`.gnu_debugaltlink`), if any.
    alt_link: Option<String>,
    /// When `file` is `None`: the identity of bytes read whole from a file that has not
    /// settled (#913).
    unsettled: Option<Unsettled>,
}

/// The dwz alt file `file` names in `.gnu_debugaltlink` (#873): its path, NUL, then
/// the alt file's build-id, shown as `path (build-id <hex>)`.
fn dwz_alt_link(file: &object::File<'_>) -> Option<String> {
    use object::{Object, ObjectSection};
    let data = file.section_by_name(".gnu_debugaltlink")?.data().ok()?;
    parse_alt_link(data)
}

/// Whether any abbreviation in `.debug_abbrev` (`data`, every table) gives an attribute a
/// form that refers into a dwz shared file: `DW_FORM_GNU_ref_alt`, `DW_FORM_GNU_strp_alt`
/// or DWARF 5's `DW_FORM_ref_sup4`, `DW_FORM_ref_sup8`, `DW_FORM_strp_sup` (#873).
/// `DW_FORM_indirect` (the form is in the DIE) and abbreviations that do not parse count
/// as yes: the shared file may then be what a lookup misses.
fn abbrevs_use_alt_forms(data: &[u8]) -> bool {
    fn uleb(data: &[u8], at: &mut usize) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *data.get(*at)?;
            *at += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut at = 0;
    while at < data.len() {
        // An abbreviation's code; 0 ends a unit's table, and the next table follows.
        let Some(code) = uleb(data, &mut at) else {
            return true;
        };
        if code == 0 {
            continue;
        }
        // Its tag and the children byte, then (attribute, form) pairs up to (0, 0).
        if uleb(data, &mut at).is_none() || data.get(at).is_none() {
            return true;
        }
        at += 1;
        loop {
            let (Some(attr), Some(form)) = (uleb(data, &mut at), uleb(data, &mut at)) else {
                return true;
            };
            if attr == 0 && form == 0 {
                break;
            }
            match gimli::DwForm(form as u16) {
                gimli::DW_FORM_GNU_ref_alt
                | gimli::DW_FORM_GNU_strp_alt
                | gimli::DW_FORM_ref_sup4
                | gimli::DW_FORM_ref_sup8
                | gimli::DW_FORM_strp_sup
                | gimli::DW_FORM_indirect => return true,
                // Its constant is in the abbreviation (a SLEB128).
                gimli::DW_FORM_implicit_const => {
                    if uleb(data, &mut at).is_none() {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn parse_alt_link(data: &[u8]) -> Option<String> {
    let nul = data.iter().position(|b| *b == 0)?;
    let path = String::from_utf8_lossy(&data[..nul]);
    let path: String = path.chars().filter(|c| !c.is_control()).take(512).collect();
    if path.is_empty() {
        return None;
    }
    let id = &data[nul + 1..];
    Some(if id.is_empty() {
        path
    } else {
        format!("{path} (build-id {})", hex::encode(&id[..id.len().min(64)]))
    })
}

thread_local! {
    static OPEN_DWARF: std::cell::RefCell<Vec<OpenDwarf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Ends an [`OpenDwarf`] when the lookup returns or unwinds.
struct OpenDwarfGuard;

impl Drop for OpenDwarfGuard {
    fn drop(&mut self) {
        OPEN_DWARF.with_borrow_mut(|open| {
            open.pop();
        });
    }
}

impl OpenDwarf {
    fn address(dwarf: &gimli::Dwarf<Reader<'_>>) -> usize {
        std::ptr::from_ref(dwarf).cast::<()>() as usize
    }

    #[must_use]
    fn enter(
        dwarf: &gimli::Dwarf<Reader<'_>>,
        file: Option<&DwarfFileId>,
        alt_link: Option<String>,
    ) -> OpenDwarfGuard {
        OPEN_DWARF.with_borrow_mut(|open| {
            open.push(OpenDwarf {
                at: Self::address(dwarf),
                file: file.cloned(),
                type_units: None,
                type_names: None,
                alt_link,
                unsettled: None,
            });
        });
        OpenDwarfGuard
    }

    /// Notes the identity of the unsettled bytes of the lookup over `dwarf` (#913).
    fn set_unsettled(dwarf: &gimli::Dwarf<Reader<'_>>, unsettled: Option<Unsettled>) {
        let at = Self::address(dwarf);
        OPEN_DWARF.with_borrow_mut(|open| {
            if let Some(o) = open.iter_mut().rev().find(|o| o.at == at) {
                o.unsettled = unsettled;
            }
        });
    }

    /// The dwz alt file of `dwarf` when a lookup over it is running on this thread.
    fn alt_link(dwarf: &gimli::Dwarf<Reader<'_>>) -> Option<String> {
        let at = Self::address(dwarf);
        OPEN_DWARF.with_borrow(|open| {
            open.iter()
                .rev()
                .find(|o| o.at == at)
                .and_then(|o| o.alt_link.clone())
        })
    }

    /// The [`TypeUnitIndex`] of `dwarf` when a lookup over it is running on this thread,
    /// built on first use; `None` outside one.
    /// The [`TypeNameIndex`] of `dwarf` when a lookup over it is running on this thread:
    /// the file's cached one, built on first use. Bytes whose identity is unknown (a file
    /// just written, or changing while read) get an index of their own that is not kept,
    /// so a lookup reads the same whether or not the file has settled (#808). That index
    /// is reused for [`UNSETTLED_INDEX_TTL`] by lookups over bytes with the same identity,
    /// and becomes the kept one when the file settles with only a future stamp having
    /// held it back (#913). `None` outside a lookup.
    fn type_names(dwarf: &gimli::Dwarf<Reader<'_>>) -> Option<Arc<TypeNameIndex>> {
        let at = Self::address(dwarf);
        let known = OPEN_DWARF.with_borrow(|open| {
            let o = open.iter().rev().find(|o| o.at == at)?;
            Some(match &o.type_names {
                Some(index) => Ok(index.clone()),
                None => Err((o.file.clone(), o.unsettled.clone())),
            })
        })?;
        let index = match known {
            Ok(index) => return Some(index),
            Err((Some(file), _)) => TYPE_NAME_INDEXES
                .kept(&file)
                .or_else(|| promote_unsettled_type_names(&file))
                .unwrap_or_else(|| {
                    TYPE_NAME_INDEXES.get_or_build(&file, || {
                        #[cfg(test)]
                        test_slow_index_build(&file.path);
                        TypeNameIndex::build(dwarf)
                    })
                }),
            Err((None, Some(unsettled))) => unsettled_type_names(&unsettled, || {
                #[cfg(test)]
                test_slow_unsettled_build(&unsettled.file.path);
                TypeNameIndex::build(dwarf)
            }),
            Err((None, None)) => Arc::new(TypeNameIndex::build(dwarf)),
        };
        OPEN_DWARF.with_borrow_mut(|open| {
            if let Some(o) = open.iter_mut().rev().find(|o| o.at == at) {
                o.type_names = Some(index.clone());
            }
        });
        Some(index)
    }

    fn type_units(dwarf: &gimli::Dwarf<Reader<'_>>) -> Option<Arc<TypeUnitIndex>> {
        let at = Self::address(dwarf);
        let known = OPEN_DWARF.with_borrow(|open| {
            let o = open.iter().rev().find(|o| o.at == at)?;
            Some(match &o.type_units {
                Some(index) => Ok(index.clone()),
                None => Err(o.file.clone()),
            })
        })?;
        let index = match known {
            Ok(index) => return Some(index),
            Err(Some(file)) => {
                TYPE_UNIT_INDEXES.get_or_build(&file, || TypeUnitIndex::build(dwarf))
            }
            Err(None) => Arc::new(TypeUnitIndex::build(dwarf)),
        };
        OPEN_DWARF.with_borrow_mut(|open| {
            if let Some(o) = open.iter_mut().rev().find(|o| o.at == at) {
                o.type_units = Some(index.clone());
            }
        });
        Some(index)
    }
}

/// Finds the definitions of a declaration-only class by scope path for one
/// `force_return`: through the file's [`DefinitionIndex`] when the bytes read have a known
/// identity, else by walking every unit.
struct ClassDefinitions<'f> {
    file: Option<&'f DwarfFileId>,
    index: std::cell::OnceCell<Option<Arc<DefinitionIndex>>>,
}

impl<'f> ClassDefinitions<'f> {
    fn new(file: Option<&'f DwarfFileId>) -> Self {
        Self {
            file,
            index: std::cell::OnceCell::new(),
        }
    }

    fn find<'a>(
        &self,
        dwarf: &gimli::Dwarf<Reader<'a>>,
        path: &[ScopeStep],
    ) -> FoundDefinitions<'a> {
        let index = self
            .index
            .get_or_init(|| self.file.map(|f| DefinitionIndex::of(f, dwarf)));
        index
            .as_ref()
            .and_then(|i| i.find(dwarf, path))
            .unwrap_or_else(|| walk_definitions(dwarf, path))
    }
}

/// Whether a constructor or assignment's parameters make it a copy or move one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefParam {
    No,
    /// First parameter a reference to the class, any others defaulted; `true` for `&&`.
    Yes(bool),
    /// First parameter a reference to the class, but other parameters without a recorded
    /// default (DW_AT_default_value is rarely written), or a type that does not resolve.
    Unsure,
}

/// [`RefParam`] of function `node` of the class at `class`. A template instantiation is
/// never a copy or move constructor.
fn ref_param(
    unit: &gimli::Unit<Reader<'_>>,
    node: gimli::EntriesTreeNode<'_, '_, Reader<'_>>,
    class: gimli::UnitOffset,
) -> RefParam {
    // (type, has a default) of each non-`this` parameter.
    let mut params = Vec::new();
    let mut children = node.children();
    while let Ok(Some(child)) = children.next() {
        let e = child.entry();
        match e.tag() {
            gimli::DW_TAG_template_type_parameter | gimli::DW_TAG_template_value_parameter => {
                return RefParam::No
            }
            gimli::DW_TAG_formal_parameter if e.attr_value(gimli::DW_AT_artificial).is_none() => {
                params.push((
                    e.attr_value(gimli::DW_AT_type),
                    e.attr_value(gimli::DW_AT_default_value).is_some(),
                ));
            }
            _ => {}
        }
    }
    let Some(((first, _), rest)) = params.split_first() else {
        return RefParam::No;
    };
    let rvalue = match first {
        Some(gimli::AttributeValue::UnitRef(r)) => match refers_to_class(unit, *r, class) {
            Some(Some(rvalue)) => rvalue,
            Some(None) => return RefParam::No,
            None => return RefParam::Unsure,
        },
        Some(_) => return RefParam::Unsure,
        None => return RefParam::No,
    };
    if rest.iter().all(|&(_, defaulted)| defaulted) {
        RefParam::Yes(rvalue)
    } else {
        RefParam::Unsure
    }
}

/// Whether the type at `r` is a reference to the class at `class` (through const /
/// volatile): `Some(Some(rvalue))` if so, `Some(None)` if not, `None` if unreadable.
fn refers_to_class(
    unit: &gimli::Unit<Reader<'_>>,
    r: gimli::UnitOffset,
    class: gimli::UnitOffset,
) -> Option<Option<bool>> {
    let rdie = unit.entry(r).ok()?;
    let rvalue = match rdie.tag() {
        gimli::DW_TAG_reference_type => false,
        gimli::DW_TAG_rvalue_reference_type => true,
        _ => return Some(None),
    };
    let mut at = rdie.attr_value(gimli::DW_AT_type);
    for _ in 0..4 {
        let Some(gimli::AttributeValue::UnitRef(o)) = at else {
            return if at.is_some() { None } else { Some(None) };
        };
        if o == class {
            return Some(Some(rvalue));
        }
        let d = unit.entry(o).ok()?;
        if !matches!(
            d.tag(),
            gimli::DW_TAG_const_type | gimli::DW_TAG_volatile_type
        ) {
            return Some(None);
        }
        at = d.attr_value(gimli::DW_AT_type);
    }
    Some(None)
}

/// Adds a C qualifier to a described type. A qualifier on a pointer goes after the `*`
/// (`int * const`), before any array bounds of an array of such pointers
/// (`int * const[2]`), in C's usual order whatever order the DWARF nests them in (gcc
/// emits `int *const restrict` as const(restrict(pointer))). Otherwise it goes before the
/// type (`const int`). gcc qualifies both an array and its element (`int *const a[2]` is
/// const(array(const(pointer(int))))), so a qualifier repeated on the same level is said
/// once.
/// Leading qualifiers of a non-pointer type are kept in the same canonical order (gcc
/// nests `const volatile int` as volatile(const(int)), clang the other way round).
fn qualify(
    (name, size): (String, Option<u64>),
    qualifier: &str,
    on_pointer: bool,
) -> (String, Option<u64>) {
    const ORDER: [&str; 4] = ["const", "volatile", "restrict", "_Atomic"];
    let name = match (on_pointer, name.rfind('*')) {
        (true, Some(star)) => {
            let (pointer, rest) = name.split_at(star + 1);
            let (tail, bounds) = rest.split_at(rest.find('[').unwrap_or(rest.len()));
            let mut quals: Vec<&str> = tail.split_whitespace().collect();
            if !quals.contains(&qualifier) {
                quals.push(qualifier);
            }
            quals.sort_by_key(|q| ORDER.iter().position(|o| o == q));
            format!("{pointer} {}{bounds}", quals.join(" "))
        }
        (true, None) => format!("{name} {qualifier}"),
        (false, _) => {
            let mut quals: Vec<&str> = Vec::new();
            let mut rest = name.as_str();
            while let Some((word, tail)) = rest.split_once(' ') {
                if !ORDER.contains(&word) {
                    break;
                }
                quals.push(word);
                rest = tail;
            }
            if !quals.contains(&qualifier) {
                quals.push(qualifier);
            }
            quals.sort_by_key(|q| ORDER.iter().position(|o| o == q));
            format!("{} {rest}", quals.join(" "))
        }
    };
    (name, size)
}

/// Whether the qualifier DIE `die` applies to a pointer, looking through any qualifiers
/// stacked between them and through arrays, whose qualifiers qualify their elements.
fn qualifies_pointer(
    unit: &gimli::Unit<Reader<'_>>,
    die: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> bool {
    let mut next = die.attr_value(gimli::DW_AT_type);
    for _ in 0..8 {
        let Some(gimli::AttributeValue::UnitRef(o)) = next else {
            return false;
        };
        let Ok(target) = unit.entry(o) else {
            return false;
        };
        match target.tag() {
            gimli::DW_TAG_pointer_type | gimli::DW_TAG_ptr_to_member_type => return true,
            gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type
            | gimli::DW_TAG_array_type => next = target.attr_value(gimli::DW_AT_type),
            _ => return false,
        }
    }
    false
}

/// Byte index where the trailing `[n]` groups of an array type name start (`int[2][3]` -> 3),
/// or the name's length when it does not end in bounds.
fn trailing_bounds_start(name: &str) -> usize {
    let mut start = name.len();
    while name[..start].ends_with(']') {
        let Some(open) = name[..start].rfind('[') else {
            break;
        };
        if !name[open + 1..start - 1]
            .bytes()
            .all(|b| b.is_ascii_digit())
        {
            break;
        }
        start = open;
    }
    start
}

/// C-style name and byte size of the type at `offset` (`int32_t`, `struct x *`, `int[4]`).
fn describe_type(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    offset: gimli::UnitOffset,
    depth: usize,
) -> (String, Option<u64>) {
    let Ok(die) = unit.entry(offset) else {
        return ("?".into(), None);
    };
    // A type unit stub (-fdebug-types-section) has no size, and under clang no name.
    if depth < 8 {
        if let Some((tu, to)) = signature_target(dwarf, unit, offset) {
            return describe_type(dwarf, &tu, to, depth + 1);
        }
    }
    let size = die
        .attr_value(gimli::DW_AT_byte_size)
        .and_then(|v| v.udata_value());
    let inner = || match die.attr_value(gimli::DW_AT_type) {
        Some(v) if depth < 8 => match resolve_ref(dwarf, unit, v) {
            Some((None, o)) => describe_type(dwarf, unit, o, depth + 1),
            Some((Some(other), o)) => describe_type(dwarf, &other, o, depth + 1),
            None => ("?".to_string(), None),
        },
        _ => ("void".to_string(), None),
    };
    let named = die_name(dwarf, unit, &die);
    match die.tag() {
        gimli::DW_TAG_pointer_type => (format!("{} *", inner().0), size.or(Some(8))),
        gimli::DW_TAG_reference_type => (format!("{} &", inner().0), size.or(Some(8))),
        gimli::DW_TAG_rvalue_reference_type => (format!("{} &&", inner().0), size.or(Some(8))),
        gimli::DW_TAG_ptr_to_member_type => {
            let class = match die.attr_value(gimli::DW_AT_containing_type) {
                Some(gimli::AttributeValue::UnitRef(o)) => {
                    unit.entry(o).ok().and_then(|c| die_name(dwarf, unit, &c))
                }
                _ => None,
            };
            // Itanium ABI: a data member pointer is an offset, a member function pointer
            // is a (function, this-adjustment) pair.
            let member_fn = matches!(
                die.attr_value(gimli::DW_AT_type),
                Some(gimli::AttributeValue::UnitRef(o))
                    if unit.entry(o).is_ok_and(|t| t.tag() == gimli::DW_TAG_subroutine_type)
            );
            (
                format!("{} {}::*", inner().0, class.as_deref().unwrap_or("?")),
                size.or(Some(if member_fn { 16 } else { 8 })),
            )
        }
        gimli::DW_TAG_const_type => qualify(inner(), "const", qualifies_pointer(unit, &die)),
        gimli::DW_TAG_volatile_type => qualify(inner(), "volatile", qualifies_pointer(unit, &die)),
        gimli::DW_TAG_atomic_type => qualify(inner(), "_Atomic", qualifies_pointer(unit, &die)),
        // `restrict` only qualifies pointers.
        gimli::DW_TAG_restrict_type => qualify(inner(), "restrict", true),
        // Rare qualifiers (UPC `shared`, D `immutable`): show the inner type, not `?`.
        gimli::DW_TAG_shared_type | gimli::DW_TAG_immutable_type => inner(),
        gimli::DW_TAG_typedef => {
            let (_, s) = inner();
            (named.unwrap_or_else(|| "?".into()), s)
        }
        gimli::DW_TAG_array_type => {
            let (elem, esize) = inner();
            // C emits one subrange per dimension, outermost first: `int m[2][3]` has [2], [3].
            let counts = array_counts(unit, offset);
            let bounds: String = counts
                .iter()
                .map(|c| format!("[{}]", c.map(|c| c.to_string()).unwrap_or_default()))
                .collect();
            let total = size.or_else(|| {
                counts
                    .iter()
                    .try_fold(esize?, |acc, c| acc.checked_mul((*c)?))
            });
            // An element that is itself an array keeps its bounds innermost.
            let (base, elem_bounds) = elem.split_at(trailing_bounds_start(&elem));
            (format!("{base}{bounds}{elem_bounds}"), total)
        }
        gimli::DW_TAG_structure_type => (
            format!("struct {}", named.as_deref().unwrap_or("<anon>")),
            size,
        ),
        gimli::DW_TAG_union_type => (
            format!("union {}", named.as_deref().unwrap_or("<anon>")),
            size,
        ),
        gimli::DW_TAG_enumeration_type => (
            format!("enum {}", named.as_deref().unwrap_or("<anon>")),
            size,
        ),
        gimli::DW_TAG_subroutine_type => ("function".into(), None),
        _ => (named.unwrap_or_else(|| "?".into()), size),
    }
}

/// Where a variable lives at one pc, from its DWARF location (expression or list entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VarLocation {
    /// `DW_OP_fbreg`: frame base + offset is the variable's address.
    FrameBase(i64),
    /// `DW_OP_addr`: a static, at this module-relative address (load bias not applied).
    Static(u64),
    /// `DW_OP_regN`: the value is in DWARF register N.
    Register(u16),
    /// `DW_OP_bregN off`: register N + offset is the variable's address.
    RegisterOffset(u16, i64),
    /// `DW_AT_const_value`: folded to a constant.
    Const(i64),
    /// No location covers this pc (optimized out or not yet live).
    Unavailable,
    /// A location expression not evaluated here (pieces, computed values, ...).
    Unsupported(String),
}

/// How a function's `DW_AT_frame_base` is computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameBaseRule {
    /// `DW_OP_call_frame_cfa`: the frame's CFA.
    Cfa,
    /// `DW_OP_regN` (offset 0) or `DW_OP_bregN off`: register N's value plus offset.
    Register(u16, i64),
    Unknown,
}

/// One parameter or local in scope at a pc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameVar {
    pub name: String,
    pub is_param: bool,
    pub type_name: String,
    pub size: Option<u64>,
    pub kind: Option<ScalarKind>,
    pub location: VarLocation,
    /// The location comes from a location list, which is exact at every pc. A single
    /// expression (typical at -O0) holds only once the prologue has run.
    pub location_listed: bool,
    pub decl_line: Option<u64>,
    /// Where the type DIE is: [`dwarf_types::frame_variables_with_graphs`] builds its type graph.
    pub type_die: Option<dwarf_types::TypeDie>,
}

/// A function's return type: name, byte size and scalar kind (`None` for aggregates);
/// `None` for void.
pub type ReturnType = Option<(String, Option<u64>, Option<ScalarKind>)>;

/// The function containing a pc and its variables in scope there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameScope {
    pub function: String,
    pub frame_base: FrameBaseRule,
    pub vars: Vec<FrameVar>,
    /// Module-relative address where the function body starts, past the prologue (the line
    /// table's `prologue_end`, else its second line row). Before it, stack slots of
    /// parameters and locals are not written yet and the frame base may still be the
    /// caller's.
    pub body_start: Option<u64>,
}

/// How the Itanium C++ ABI returns the return type of the function covering `rel_pc` in
/// `path`: a class non-trivial for the purposes of calls comes back through a hidden
/// pointer (sret) whatever its size. Separate from [`find_frame_scope`] because classifying
/// a declaration-only class reads the whole DWARF; only `force_return` needs it.
/// Returns the [`ReturnType`] with its passing; only
/// an aggregate (no scalar kind) is classified, a scalar is `Value`. One DWARF read.
pub fn return_passing(path: &str, rel_pc: u64) -> Result<(ReturnType, CallPassing)> {
    with_identified_dwarf(path, |dwarf, file| {
        let Some((unit, offset)) = find_subprogram(dwarf, rel_pc)? else {
            return Ok(None);
        };
        let sub = unit.entry(offset)?;
        let origin = origin_info_with(dwarf, &unit, &sub, OriginMode::Return);
        let passing = match &origin.ty {
            Some((_, _, None)) => {
                let definitions = ClassDefinitions::new(file);
                let mode = OriginMode::ReturnPassing(&definitions);
                origin_info_with(dwarf, &unit, &sub, mode).ty_passing
            }
            _ => CallPassing::Value,
        };
        Ok(Some((origin.ty, passing)))
    })?
    .ok_or_else(|| anyhow!("no DWARF function covers pc 0x{rel_pc:x} in {path} (built with -g?)"))
}

/// The unit and DIE offset of the subprogram covering `rel_pc`.
fn find_subprogram<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    rel_pc: u64,
) -> Result<Option<(gimli::Unit<Reader<'a>>, gimli::UnitOffset)>> {
    let mut units = dwarf.units();
    while let Some(header) = units.next()? {
        let unit = dwarf.unit(header)?;
        if !ranges_cover(dwarf.unit_ranges(&unit)?, rel_pc)? {
            continue;
        }
        let mut found = None;
        let mut entries = unit.entries();
        while let Some(entry) = entries.next_dfs()? {
            if entry.tag() == gimli::DW_TAG_subprogram
                && ranges_cover(dwarf.die_ranges(&unit, entry)?, rel_pc)?
            {
                found = Some(entry.offset());
                break;
            }
        }
        if let Some(offset) = found {
            return Ok(Some((unit, offset)));
        }
    }
    Ok(None)
}

/// Parameters and locals in scope at module-relative `rel_pc` (lexical blocks only when
/// they cover the pc; inlined callees are left out), read by
/// [`dwarf_types::frame_variables_with_graphs`].
fn find_frame_scope(dwarf: &gimli::Dwarf<Reader<'_>>, rel_pc: u64) -> Result<Option<FrameScope>> {
    let Some((unit, offset)) = find_subprogram(dwarf, rel_pc)? else {
        return Ok(None);
    };
    let sub = unit.entry(offset)?;
    // An out-of-line definition names itself through DW_AT_specification, a concrete
    // instance of an inlined function through DW_AT_abstract_origin.
    let origin = origin_info_with(dwarf, &unit, &sub, OriginMode::Plain);
    let function = origin.name.unwrap_or_else(|| "<anon>".into());
    let frame_base = match sub.attr_value(gimli::DW_AT_frame_base) {
        Some(gimli::AttributeValue::Exprloc(e)) => frame_base_rule(e, unit.encoding()),
        _ => FrameBaseRule::Unknown,
    };
    let mut vars = Vec::new();
    let mut tree = unit.entries_tree(Some(offset))?;
    collect_vars(dwarf, &unit, tree.root()?, rel_pc, &mut vars)?;
    // The range holding the pc; the body start is looked up inside it.
    let mut span = None;
    let mut ranges = dwarf.die_ranges(&unit, &sub)?;
    while let Some(r) = ranges.next()? {
        if rel_pc >= r.begin && rel_pc < r.end {
            span = Some((r.begin, r.end));
        }
    }
    let body_start = match span {
        Some((low, high)) => body_start(&unit, low, high)?,
        None => None,
    };
    Ok(Some(FrameScope {
        function,
        frame_base,
        vars,
        body_start,
    }))
}

/// Where the body of the function starting at `low` begins: the first line row in it marked
/// `prologue_end`, else the first row after `low` that starts a new source line, else (a
/// one-line function: gcc -O0 puts every row on the same line) the second statement row
/// (gdb's prologue skip). `None` without a line program.
fn body_start(unit: &gimli::Unit<Reader<'_>>, low: u64, high: u64) -> Result<Option<u64>> {
    let Some(program) = unit.line_program.clone() else {
        return Ok(None);
    };
    let mut rows = program.rows();
    let mut first_line: Option<u64> = None;
    let mut fallback = None;
    let mut second_stmt = None;
    let mut in_fn = false;
    while let Some((_, row)) = rows.next_row()? {
        if row.end_sequence() {
            if in_fn {
                break;
            }
            continue;
        }
        let addr = row.address();
        if addr == low {
            in_fn = true;
            if first_line.is_none() {
                first_line = row.line().map(|l| l.get());
            }
        }
        if !in_fn || addr < low {
            continue;
        }
        if addr >= high {
            break;
        }
        if row.prologue_end() && addr > low {
            return Ok(Some(addr));
        }
        if addr > low && row.is_stmt() {
            if second_stmt.is_none() {
                second_stmt = Some(addr);
            }
            if fallback.is_none() && row.line().map(|l| l.get()) != first_line {
                fallback = Some(addr);
            }
        }
    }
    Ok(fallback.or(second_stmt))
}

fn ranges_cover(mut ranges: gimli::RangeIter<Reader<'_>>, pc: u64) -> Result<bool> {
    while let Some(r) = ranges.next()? {
        if pc >= r.begin && pc < r.end {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_vars<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    node: gimli::EntriesTreeNode<'_, '_, Reader<'a>>,
    pc: u64,
    out: &mut Vec<FrameVar>,
) -> Result<()> {
    let mut children = node.children();
    while let Some(child) = children.next()? {
        let e = child.entry();
        match e.tag() {
            gimli::DW_TAG_formal_parameter | gimli::DW_TAG_variable => {
                // Name, type and line may live on the abstract origin; the location is
                // always the concrete DIE's own.
                let info = origin_info(dwarf, unit, e);
                let Some(name) = info.name else {
                    continue;
                };
                let (type_name, size, kind) = info.ty.unwrap_or(("?".to_string(), None, None));
                out.push(FrameVar {
                    name,
                    is_param: e.tag() == gimli::DW_TAG_formal_parameter,
                    type_name,
                    size,
                    kind,
                    location: var_location(dwarf, unit, e, pc)?,
                    location_listed: e
                        .attr_value(gimli::DW_AT_location)
                        .is_some_and(|a| !matches!(a, gimli::AttributeValue::Exprloc(_))),
                    decl_line: info.decl_line,
                    type_die: info.ty_die,
                });
            }
            gimli::DW_TAG_lexical_block => {
                // A block with no ranges spans its whole parent.
                let has_ranges = e.attr_value(gimli::DW_AT_low_pc).is_some()
                    || e.attr_value(gimli::DW_AT_ranges).is_some();
                if !has_ranges || ranges_cover(dwarf.die_ranges(unit, e)?, pc)? {
                    collect_vars(dwarf, unit, child, pc, out)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn var_location<'a>(
    dwarf: &gimli::Dwarf<Reader<'a>>,
    unit: &gimli::Unit<Reader<'a>>,
    e: &gimli::DebuggingInformationEntry<Reader<'a>>,
    pc: u64,
) -> Result<VarLocation> {
    let Some(attr) = e.attr_value(gimli::DW_AT_location) else {
        return Ok(match e.attr_value(gimli::DW_AT_const_value) {
            // gcc emits a folded double (or any value up to 8 bytes) as a block of its
            // little-endian bytes.
            Some(gimli::AttributeValue::Block(b)) if b.len() <= 8 => {
                let mut word = [0u8; 8];
                word[..b.len()].copy_from_slice(b.slice());
                VarLocation::Const(i64::from_le_bytes(word))
            }
            Some(v) => v
                .sdata_value()
                .or_else(|| v.udata_value().and_then(|u| i64::try_from(u).ok()))
                .map_or(
                    VarLocation::Unsupported("const_value".into()),
                    VarLocation::Const,
                ),
            None => VarLocation::Unavailable,
        });
    };
    // DWARF 5 (clang's default) names statics by index into .debug_addr.
    let addrx = |i: gimli::DebugAddrIndex<usize>| dwarf.address(unit, i).ok();
    if let gimli::AttributeValue::Exprloc(expr) = attr {
        return Ok(location_expr(expr, unit.encoding(), &addrx));
    }
    let Some(mut list) = dwarf.attr_locations(unit, attr)? else {
        return Ok(VarLocation::Unsupported("location form".into()));
    };
    while let Some(entry) = list.next()? {
        if pc >= entry.range.begin && pc < entry.range.end {
            return Ok(location_expr(entry.data, unit.encoding(), &addrx));
        }
    }
    Ok(VarLocation::Unavailable)
}

/// A one-operation location expression; anything longer is reported, not evaluated.
fn location_expr(
    expr: gimli::Expression<Reader<'_>>,
    encoding: gimli::Encoding,
    addrx: &dyn Fn(gimli::DebugAddrIndex<usize>) -> Option<u64>,
) -> VarLocation {
    let mut ops = expr.operations(encoding);
    let first = match ops.next() {
        Ok(Some(op)) => op,
        Ok(None) => return VarLocation::Unavailable,
        Err(e) => return VarLocation::Unsupported(format!("bad expression: {e}")),
    };
    let rest = !matches!(ops.next(), Ok(None));
    match first {
        _ if rest => VarLocation::Unsupported(format!("{first:?} + more")),
        gimli::Operation::FrameOffset { offset } => VarLocation::FrameBase(offset),
        gimli::Operation::Address { address } => VarLocation::Static(address),
        gimli::Operation::AddressIndex { index } => match addrx(index) {
            Some(address) => VarLocation::Static(address),
            None => VarLocation::Unsupported(format!("addrx {} not in .debug_addr", index.0)),
        },
        gimli::Operation::Register { register } => VarLocation::Register(register.0),
        gimli::Operation::RegisterOffset {
            register, offset, ..
        } => VarLocation::RegisterOffset(register.0, offset),
        other => VarLocation::Unsupported(format!("{other:?}")),
    }
}

fn frame_base_rule(
    expr: gimli::Expression<Reader<'_>>,
    encoding: gimli::Encoding,
) -> FrameBaseRule {
    let mut ops = expr.operations(encoding);
    match ops.next() {
        Ok(Some(gimli::Operation::CallFrameCFA)) => FrameBaseRule::Cfa,
        Ok(Some(gimli::Operation::Register { register })) => FrameBaseRule::Register(register.0, 0),
        Ok(Some(gimli::Operation::RegisterOffset {
            register, offset, ..
        })) => FrameBaseRule::Register(register.0, offset),
        _ => FrameBaseRule::Unknown,
    }
}

/// x86-64 DWARF register number → `user_regs_struct` name (System V psABI numbering).
pub fn dwarf_reg_name(n: u16) -> Option<&'static str> {
    Some(match n {
        0 => "rax",
        1 => "rdx",
        2 => "rcx",
        3 => "rbx",
        4 => "rsi",
        5 => "rdi",
        6 => "rbp",
        7 => "rsp",
        8 => "r8",
        9 => "r9",
        10 => "r10",
        11 => "r11",
        12 => "r12",
        13 => "r13",
        14 => "r14",
        15 => "r15",
        16 => "rip",
        _ => return None,
    })
}
