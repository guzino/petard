// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `print_value` (#445): a typed value at an address, rendered gdb-like within a budget
//! over the DWARF type graph. Read-only: it reads target memory and nothing else.

use super::*;
use crate::symbols::dwarf_types::{self, TyId, TypeGraph};
use crate::value_render::{self, Budget, Rendered, Target};

/// Live target memory and symbols for [`value_render`].
pub(super) struct ProcTarget<'r> {
    pub via: Pid,
    pub resolver: &'r Resolver,
}

impl Target for ProcTarget<'_> {
    fn read(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        read_proc_mem(self.via, addr, &mut buf).ok()?;
        Some(buf)
    }

    fn symbol(&self, addr: u64) -> Option<String> {
        self.resolver.locate(addr)?.symbol_offset()
    }
}

/// `ty` of `g` at `addr`, rendered compactly for `frame_locals` and `type_layout`.
pub(super) fn render_compact(
    via: Pid,
    resolver: &Resolver,
    g: &TypeGraph,
    ty: TyId,
    addr: u64,
) -> Rendered {
    value_render::render(g, ty, addr, &Budget::COMPACT, &ProcTarget { via, resolver })
}

/// Upper limits on what one call may ask for.
const MAX_DEPTH: u64 = 8;
const MAX_ELEMS: u64 = 1000;
const MAX_STRING: u64 = 65536;
const MAX_BYTES: u64 = 1 << 20;

/// `print_value` arguments.
pub struct PrintValueArgs<'a> {
    pub addr: &'a Value,
    pub ty: Option<&'a str>,
    pub depth: Option<u64>,
    pub max_elems: Option<u64>,
    pub max_bytes: Option<u64>,
    pub max_string: Option<u64>,
}

impl DebugSession {
    /// `print_value`: the value of `ty` at `addr`, or of the global `addr` names when no
    /// type is given.
    pub fn print_value(&mut self, a: PrintValueArgs<'_>) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        // `&g_obj` is the address of `g_obj`, as a C programmer writes it.
        let stripped;
        let addr_arg = match a.addr.as_str() {
            Some(s) if s.trim_start().starts_with('&') => {
                stripped = Value::from(s.trim_start()[1..].trim());
                &stripped
            }
            _ => a.addr,
        };
        let addr = self.resolve_addr(addr_arg)?;
        let resolver = self.resolver()?;
        let main = resolver.main_module_path().map_err(|e| anyhow!(e))?;
        // The type is looked up in the module holding the address first, then the main one.
        let mut modules = Vec::new();
        let held = resolver.module_of(addr);
        if let Some((path, _, _)) = &held {
            modules.push(path.clone());
        }
        if !modules.contains(&main) {
            modules.push(main);
        }
        let depth = a.depth.unwrap_or(2).min(MAX_DEPTH) as usize;
        let mut graph = None;
        let mut why = Vec::new();
        for m in &modules {
            let found = match a.ty {
                Some(t) => dwarf_types::graph_for_name(m, t, depth).map(Some),
                // Without a type, the variable's own DIE gives it: the one whose storage
                // is the address the name resolved to, in the module holding it (#876),
                // never another unit's variable of the same name.
                None => match (addr_arg.as_str(), &held) {
                    (Some(name), Some((path, rel, _))) if path == m => {
                        dwarf_types::graph_for_variable_at(m, name.trim(), Some(*rel), depth)
                    }
                    _ => Ok(None),
                },
            };
            match found {
                Ok(Some(g)) => {
                    graph = Some((m.clone(), g));
                    break;
                }
                Ok(None) => {}
                Err(e) => why.push(format!("{e:#}")),
            }
        }
        // A copy-relocated global (`stdout`, `environ` in a PIE, #881): the program's
        // DWARF only declares it, so no variable is at the program's copy. Its type is the
        // one library defining it gives its own copy, as gdb does, and the address stays
        // the program's copy, the one the code reads. Only for the target of an
        // R_X86_64_COPY relocation, and only when the type is exactly as large as both
        // copies: a library changed since the program was linked has another layout.
        let mut copy_note = None;
        let mut copy_why = None;
        if let (None, None, Some(_)) = (&graph, a.ty, addr_arg.as_str()) {
            match resolver.copy_relocation_at(addr) {
                None => {}
                Some(Err(why)) => copy_why = Some(why),
                Some(Ok(c)) => {
                    let lib = c.lib.rsplit('/').next().unwrap_or(&c.lib).to_string();
                    let name = &c.name;
                    let copy = format!(
                        "{name} is the program's copy (an R_X86_64_COPY relocation) of \
                         {lib}'s variable"
                    );
                    match dwarf_types::graph_for_variable_at(&c.lib, name, Some(c.lib_rel), depth) {
                        Ok(Some(g)) => {
                            let size = g.size(g.root);
                            if size == Some(c.copy_size) && size == Some(c.lib_size) {
                                copy_note = Some(format!(
                                    "the type is {}'s definition of {name}; the program's \
                                     copy (a copy relocation), at 0x{addr:x}, is what is read",
                                    c.lib
                                ));
                                graph = Some((c.lib.clone(), g));
                            } else {
                                copy_why = Some(format!(
                                    "{copy}, but its type there, {}, is {} bytes and the \
                                     program's copy {} (st_size; {lib}'s symbol is {}): the \
                                     library loaded is not the one the program was linked \
                                     against",
                                    g.name(g.root),
                                    size.map_or_else(|| "unknown".to_string(), |s| s.to_string()),
                                    c.copy_size,
                                    c.lib_size
                                ));
                            }
                        }
                        Ok(None) => {
                            copy_why =
                                Some(format!("{copy}, and {lib}'s DWARF has no variable at it"));
                        }
                        Err(e) => {
                            copy_why = Some(format!("{copy}, whose DWARF is unreadable: {e:#}"))
                        }
                    }
                }
            }
        }
        let Some((module, g)) = graph else {
            if a.ty.is_none() {
                let why = copy_why.map(|w| format!("; {w}")).unwrap_or_default();
                bail!(
                    "type required: no global variable in the DWARF is at 0x{addr:x}, where {} \
                     resolved{why} (give type, e.g. \"struct obj\")",
                    addr_arg
                );
            }
            bail!("{}", why.join("; "));
        };
        let budget = Budget {
            depth,
            max_elems: a.max_elems.unwrap_or(16).clamp(1, MAX_ELEMS) as usize,
            max_string: a.max_string.unwrap_or(256).clamp(1, MAX_STRING) as usize,
            max_bytes: a.max_bytes.unwrap_or(4096).clamp(1, MAX_BYTES) as usize,
            max_output: Budget::DEFAULT
                .max_output
                .max(a.max_bytes.unwrap_or(0) as usize * 4)
                .min(1 << 20),
        };
        let r = value_render::render(
            &g,
            g.root,
            addr,
            &budget,
            &ProcTarget {
                via,
                resolver: &resolver,
            },
        );
        let mut out = serde_json::json!({
            "type": g.name(g.root),
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "size": g.size(g.root),
            "text": r.text,
            "truncated": !r.truncated_by.is_empty(),
            "truncated_by": r.truncated_by,
            "bytes_read": r.bytes_read,
            "module": module,
        });
        if let Some(note) = copy_note {
            out["type_from"] = Value::from(note);
        }
        if r.unreadable {
            out["note"] = Value::from(format!("0x{addr:x} is not readable in the target"));
        }
        if g.capped {
            out["note"] =
                Value::from("the type graph hit its node limit: some types read as opaque");
        }
        Ok(out)
    }
}

impl DebugSession {
    /// The modules whose type index a `print_value` or `type_layout` call at `addr` reads
    /// first: the one holding a numeric `addr`, then the main one. Empty without a
    /// target. Reads no target memory.
    pub fn type_index_paths(&mut self, addr: Option<&Value>) -> Vec<String> {
        let Ok(resolver) = self.resolver() else {
            return Vec::new();
        };
        let numeric = addr.and_then(|v| {
            v.as_u64().or_else(|| {
                let s = v.as_str()?.trim();
                let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
                u64::from_str_radix(hex, 16).ok()
            })
        });
        let mut paths = Vec::new();
        if let Some((path, _, _)) = numeric.and_then(|a| resolver.module_of(a)) {
            paths.push(path);
        }
        if let Ok(main) = resolver.main_module_path() {
            if !paths.contains(&main) {
                paths.push(main);
            }
        }
        paths
    }
}
