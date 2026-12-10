// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Runtime and language detection (Go, Lua, LuaJIT) and `evaluate`.

use super::*;

impl DebugSession {
    /// JIT / dynamic-language hints from the binary path, maps and loaded symbols.
    pub fn runtime_info(&mut self) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let pid = self.require_pid()?;
        let maps = parse_maps(via.as_raw()).map_err(|e| self.escalate_gone(e))?;
        let binary = self
            .active_slot()
            .ok()
            .and_then(|s| s.binary.clone())
            .unwrap_or_default();
        let resolver = self.resolver().ok();
        let has_symbol = |name: &str| resolver.as_ref().is_some_and(|r| r.has_symbol(name));
        let go_build = go_build_info(&format!("/proc/{}/exe", via.as_raw()));
        let (hints, evidence) = runtime_language_hints(
            &binary,
            &maps,
            &has_symbol,
            go_build.as_ref().map(|g| g.section),
        );
        let go_version = if hints.iter().any(|h| h == "go") {
            resolver
                .as_ref()
                .and_then(|r| r.resolve_str("runtime.buildVersion").ok())
                .and_then(|addr| read_go_version(via, addr))
                .or_else(|| go_build.and_then(|g| g.version))
        } else {
            None
        };
        let luajit = hints.iter().any(|h| h == "luajit");
        let jit_regions: Vec<_> = maps
            .iter()
            .filter(|m| m.perms.contains('x') && (m.path.is_empty() || m.path == "[anon]"))
            .map(|m| {
                let mut region = serde_json::json!({
                    "start": m.start,
                    "end": m.end,
                    "start_hex": format!("0x{:x}", m.start),
                    "end_hex": format!("0x{:x}", m.end),
                    "perms": m.perms,
                    "path": m.path,
                    "perf_map_entries": resolver
                        .as_ref()
                        .map_or(0, |r| r.perf_map_entries_in(m.start, m.end)),
                });
                if luajit && m.perms.starts_with("r-x") {
                    region["tag"] = "luajit_mcode_candidate".into();
                }
                region
            })
            .collect();
        let perf_map = resolver.as_ref().and_then(|r| r.perf_map_summary());
        let mut notes = vec![
            "Executable anonymous maps often hold JIT/dynamic code",
            "Software breakpoints in JIT regions can be invalidated on recompile; prefer hardware breakpoints or re-plant after codegen",
        ];
        if perf_map.is_none() && !jit_regions.is_empty() {
            notes.push(
                "No /tmp/perf-<pid>.map names this JIT code; enable one with PYTHONPERFSUPPORT=1 or python -X perf, node --perf-basic-prof, LuaJIT built with XCFLAGS=-DLUAJIT_USE_PERFTOOLS, or HotSpot jcmd <pid> Compiler.perfmap",
            );
        }
        let process_id = self.ir.process_node_id();
        if let Some(ref pid_node) = process_id {
            self.ir
                .note_runtime_hints(pid_node, &hints, jit_regions.len());
            let view: Vec<(u64, u64, &str, &str)> = maps
                .iter()
                .filter(|m| m.perms.contains('x') && (m.path.is_empty() || m.path.starts_with('[')))
                .take(32)
                .map(|m| (m.start, m.end, m.perms.as_str(), m.path.as_str()))
                .collect();
            self.ir.tag_jit_regions(pid_node, &view);
        }
        let mut out = serde_json::json!({
            "pid": pid.as_raw(),
            "binary": binary,
            "hints": hints,
            "evidence": evidence,
            "jit_like_executable_anon": jit_regions.len(),
            "jit_regions": jit_regions,
            "perf_map": perf_map,
            "notes": notes,
            // ASan's runtime is in the process (#499): its init symbol, from libasan or
            // linked in statically.
            "sanitizers": if has_symbol("__asan_init") { vec!["asan"] } else { Vec::new() },
        });
        if let Some(v) = go_version {
            out["go_version"] = v.into();
        }
        // Every mapped ELF with its build-id, sha256 and first DWARF producer (#453).
        let _ = self.sync_modules_now(pid.as_raw());
        out["modules"] = process_id
            .as_deref()
            .map(|p| self.ir.modules_of(p))
            .unwrap_or_default()
            .into();
        // Files past the per-process cap were not identified: say how many.
        if let Some(n) = process_id.as_deref().and_then(|p| self.ir.nodes.get(p)) {
            for k in ["modules_truncated", "modules_note"] {
                if let Some(v) = n.props.get(k) {
                    out[k] = v.clone();
                }
            }
        }
        Ok(out)
    }

    pub fn evaluate(&mut self, expr: &str) -> Result<serde_json::Value> {
        let via = self.mem_pid()?;
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let compiled = crate::eval::compile(expr, &regs, &mut self.symbol_lookup())?;
        // `tid`, `thread_name` and `caller()` are the current thread's (#458); memory is
        // read through the process.
        self.with_cond_ctx(tid, &regs, |ctx, _| {
            compiled.eval_in(
                &regs,
                |addr, len| {
                    let mut buf = vec![0u8; len];
                    read_proc_mem(via, addr, &mut buf)?;
                    Ok(buf)
                },
                ctx,
            )
        })
    }

    /// Symbol lookup for compiling an expression (#441): names resolve in the modules
    /// mapped now, at their live addresses. The maps are read once, at the first name;
    /// a name several modules define may read the modules' relocated slots.
    pub(super) fn symbol_lookup(
        &mut self,
    ) -> impl FnMut(Option<&str>, &str) -> Result<Option<crate::eval::SymInfo>> + '_ {
        let mut resolver: Option<std::result::Result<(Resolver, Pid), String>> = None;
        move |module: Option<&str>, name: &str| {
            let r = resolver.get_or_insert_with(|| {
                let via = self.mem_pid().map_err(|e| format!("{e:#}"))?;
                let r = self.resolver().map_err(|e| format!("{e:#}"))?;
                Ok((r, via))
            });
            match r {
                Ok((r, via)) => {
                    let via = *via;
                    // `caller("file.c:12")` (#458): the sized function holding that line.
                    // Only caller() asks, through the marker module.
                    if module == Some(crate::eval::FILE_LINE_MODULE) {
                        let (file, line) = crate::symbols::split_file_line(name)
                            .ok_or_else(|| anyhow!("`{name}` is not file:line"))?;
                        let at = r.resolve_str(name)?;
                        let (addr, size) = r.function_bounds(at).ok_or_else(|| {
                            anyhow!("{file}:{line} is in no sized function symbol")
                        })?;
                        return Ok(Some(crate::eval::SymInfo {
                            addr,
                            size,
                            func: true,
                            module: r.module_of(addr).map(|(m, _, _)| {
                                m.rsplit('/').next().unwrap_or_default().to_string()
                            }),
                        }));
                    }
                    let mut read_word = |addr: u64| {
                        let mut buf = [0u8; 8];
                        read_proc_mem(via, addr, &mut buf).ok()?;
                        Some(u64::from_le_bytes(buf))
                    };
                    r.eval_symbol(module, name, &mut read_word)
                }
                Err(e) => bail!("no symbols for the target: {e}"),
            }
        }
    }
}

/// Language/runtime hints from the binary path, the maps and the loaded symbols
/// (`has_symbol` asks whether any loaded module defines a name), with the evidence
/// behind each hint.
pub(super) fn runtime_language_hints(
    binary: &str,
    maps: &[MapEntry],
    has_symbol: &dyn Fn(&str) -> bool,
    go_section: Option<&str>,
) -> (Vec<String>, serde_json::Map<String, serde_json::Value>) {
    let mut found: Vec<(&str, String)> = Vec::new();
    let mut add = |hint: &'static str, why: String| found.push((hint, why));
    let mapped = |needle: &str| maps.iter().find(|m| m.path.contains(needle));
    let lower = binary.to_ascii_lowercase();
    if lower.contains("python") {
        add("python", "binary path".into());
    } else if let Some(m) = mapped("libpython") {
        add("python", format!("mapped {}", m.path));
    }
    if lower.contains("node") {
        add("javascript/node", "binary path".into());
    } else if let Some(m) = maps
        .iter()
        .find(|m| m.path.contains("libnode") || m.path.contains("v8"))
    {
        add("javascript/node", format!("mapped {}", m.path));
    }
    // The Go linker names assembly functions with their ABI: `runtime.goexit.abi0`.
    let go_exit = ["runtime.goexit", "runtime.goexit.abi0"]
        .into_iter()
        .find(|s| has_symbol(s));
    if let (true, Some(exit)) = (has_symbol("runtime.main"), go_exit) {
        add("go", format!("symbols runtime.main and {exit}"));
    } else if let Some(section) = go_section {
        add("go", format!("section {section}"));
    }
    // LuaJIT also exports the Lua C API (`lua_newstate`), so it is checked first.
    if let Some(sym) = ["luaJIT_setmode", "lj_vm_exit_handler"]
        .into_iter()
        .find(|s| has_symbol(s))
    {
        add("luajit", format!("symbol {sym}"));
    } else if let Some(m) = mapped("libluajit") {
        add("luajit", format!("mapped {}", m.path));
    } else if has_symbol("lua_newstate") {
        add("lua", "symbol lua_newstate".into());
    } else if let Some(m) = mapped("liblua") {
        add("lua", format!("mapped {}", m.path));
    }
    if maps
        .iter()
        .any(|m| m.perms.contains('x') && (m.path.is_empty() || m.path.starts_with("[anon")))
    {
        add(
            "jit_or_anon_executable",
            "executable anonymous mapping".into(),
        );
    }
    if found.is_empty() {
        found.push(("native_or_unknown", "no runtime marker matched".into()));
    }
    let hints = found.iter().map(|(h, _)| h.to_string()).collect();
    let evidence = found
        .into_iter()
        .map(|(h, why)| (h.to_string(), why.into()))
        .collect();
    (hints, evidence)
}

/// What the main executable's Go-only sections say: which one marks it as Go, and the
/// toolchain version from `.go.buildinfo` (both survive `strip`).
pub(super) struct GoBuildInfo {
    pub(super) section: &'static str,
    pub(super) version: Option<String>,
}

fn go_build_info(exe: &str) -> Option<GoBuildInfo> {
    use object::{Object, ObjectSection};
    let file = std::fs::File::open(exe).ok()?;
    let cache = object::read::ReadCache::new(file);
    let elf = object::File::parse(&cache).ok()?;
    if let Some(section) = elf.section_by_name(".go.buildinfo") {
        let version = section.data().ok().and_then(go_buildinfo_version);
        return Some(GoBuildInfo {
            section: ".go.buildinfo",
            version,
        });
    }
    elf.section_by_name(".note.go.buildid")
        .map(|_| GoBuildInfo {
            section: ".note.go.buildid",
            version: None,
        })
}

/// The version string of a Go 1.18+ `.go.buildinfo` header (`"\xff Go buildinf:"`, pointer
/// size, flags with bit 2 = strings inline, padding to 32 bytes, then a uvarint length and
/// the bytes). Older layouts store pointers instead and give `None`.
pub(super) fn go_buildinfo_version(data: &[u8]) -> Option<String> {
    const MAGIC: &[u8] = b"\xff Go buildinf:";
    const FLAGS_VERSION_INLINE: u8 = 2;
    if !data.starts_with(MAGIC) || data.get(MAGIC.len() + 1)? & FLAGS_VERSION_INLINE == 0 {
        return None;
    }
    let rest = data.get(32..)?;
    let (mut len, mut shift, mut used) = (0usize, 0u32, 0usize);
    for &b in rest.iter().take(4) {
        len |= usize::from(b & 0x7f) << shift;
        used += 1;
        if b & 0x80 == 0 {
            let version = rest.get(used..used + len)?;
            let version = std::str::from_utf8(version).ok()?;
            return (!version.is_empty()).then(|| version.to_string());
        }
        shift += 7;
    }
    None
}

/// Go's `runtime.buildVersion` string header (ptr, len) at `addr`, read from the live
/// target; at most 32 bytes of the string.
fn read_go_version(pid: Pid, addr: u64) -> Option<String> {
    let mut header = [0u8; 16];
    read_proc_mem(pid, addr, &mut header).ok()?;
    let ptr = u64::from_le_bytes(header[..8].try_into().ok()?);
    let len = u64::from_le_bytes(header[8..].try_into().ok()?);
    if ptr == 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len.min(32) as usize];
    read_proc_mem(pid, ptr, &mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}
