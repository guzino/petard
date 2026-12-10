// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! AddressSanitizer targets (#499): detection before spawn, the `ASAN_OPTIONS` that make
//! a report stop the process, internal breakpoints on the runtime's report functions,
//! and the `kind: "sanitizer"` stop and report parsing built on them.
//!
//! Flow: `launch` with `sanitizer: "auto"` finds ASan in the binary ([`asan_in_binary`]),
//! adds `abort_on_error=1:halt_on_error=1` to the caller's `ASAN_OPTIONS`
//! ([`asan_stop_defaults`]), runs the new process to its ELF entry point so `libasan`
//! is mapped ([`run_to_entry`]), and plants internal int3s on `__asan::ReportGenericError`
//! (bad accesses), `__asan::ReportDoubleFree` and `__asan::ReportFreeNotMalloced`
//! ([`DebugSession::arm_sanitizer`]). A hit there is reported as `kind: "sanitizer"`
//! with the fields read from the function's arguments, before the report prints
//! ([`DebugSession::sanitizer_stop`]); the SIGABRT after the report carries the parsed
//! report ([`parse_asan_report`]).

use super::*;

/// Ids of the internal report breakpoints, from [`SANITIZER_BP_FIRST`] up to `u64::MAX`:
/// no agent id reaches them, and the agent-facing lists (`breakpoint_limits`, the IR,
/// `remove_breakpoint`, `shares_site_with`, `also_hit`, exec rows) leave them out.
pub(super) const SANITIZER_BP_FIRST: u64 = u64::MAX - 7;

/// Whether `id` is an internal ASan report breakpoint.
pub(super) fn is_sanitizer_bp(id: u64) -> bool {
    id >= SANITIZER_BP_FIRST
}

/// x86-64 Linux ASan shadow: `(addr >> 3) + 0x7fff8000`.
const ASAN_SHADOW_OFFSET: u64 = 0x7fff_8000;

/// `launch`'s `sanitizer` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SanitizerMode {
    /// Detect ASan and arm the stop (the default).
    Auto,
    /// Set and plant nothing for #499 (the `detect_leaks=0` default of #473 stays).
    Off,
}

impl SanitizerMode {
    pub fn parse(v: Option<&Value>) -> Result<Self> {
        match v {
            None | Some(Value::Null) => Ok(Self::Auto),
            Some(Value::String(s)) if s == "auto" => Ok(Self::Auto),
            Some(Value::String(s)) if s == "off" => Ok(Self::Off),
            Some(other) => bail!("sanitizer must be \"auto\" or \"off\", got {other}"),
        }
    }
}

/// Which report function an internal breakpoint sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReportFn {
    /// `__asan::ReportGenericError(pc, bp, sp, addr, is_write, access_size, ...)` or
    /// `__asan_report_error` (same first six arguments): fields from the registers.
    Generic,
    /// `__asan::ReportDoubleFree(addr, stack)`: `free` of a freed chunk.
    DoubleFree,
    /// `__asan::ReportFreeNotMalloced(addr, stack)`: `free` of a pointer malloc never
    /// returned.
    FreeNotMalloced,
    /// `__sanitizer::Die()`, only when no report function above is defined: the report
    /// has printed; fields from its text.
    Die,
}

/// One internal report breakpoint.
#[derive(Debug, Clone)]
pub(super) struct SanitizerSite {
    pub(super) id: u64,
    pub(super) function: &'static str,
    pub(super) report_fn: ReportFn,
}

/// The armed ASan stops of a target.
#[derive(Debug, Clone)]
pub(super) struct SanitizerHook {
    pub(super) sites: Vec<SanitizerSite>,
}

/// Why the binary at `path` is ASan-instrumented: the `__asan_init` symbol (defined in
/// a `-static-libasan` or clang binary, imported otherwise) or a `DT_NEEDED`
/// `libasan.so` / `libclang_rt.asan` in `.dynstr`. `None` when it is not, or cannot be
/// read. A binary that only `dlopen`s an ASan library is not detected.
pub(super) fn asan_in_binary(path: &str) -> Option<&'static str> {
    use object::{Object, ObjectSection, ObjectSymbol};
    let data = fs::read(path).ok()?;
    let file = object::File::parse(&*data).ok()?;
    let has_init = file
        .symbols()
        .chain(file.dynamic_symbols())
        .any(|s| s.name().is_ok_and(|n| n == "__asan_init"));
    if has_init {
        return Some("symbol __asan_init in the binary");
    }
    let dynstr = file.section_by_name(".dynstr")?.data().ok()?;
    let needs = |lib: &[u8]| dynstr.windows(lib.len()).any(|w| w == lib);
    (needs(b"libasan.so") || needs(b"libclang_rt.asan"))
        .then_some("DT_NEEDED ASan runtime in the binary")
}

/// Whether an options string sets `key` (sanitizers split on `:`, `,` and whitespace).
fn sets_option(options: &str, key: &str) -> bool {
    options
        .split(|c: char| c == ':' || c == ',' || c.is_whitespace())
        .any(|o| o.split_once('=').is_some_and(|(k, _)| k == key))
}

/// The `ASAN_OPTIONS` defaults that make a report stop the process (#499):
/// `abort_on_error=1` (SIGABRT, a signal stop the process survives, instead of `_exit`)
/// and `halt_on_error=1`, each only when the effective `ASAN_OPTIONS` (what
/// `sanitizer_env_defaults` set, else the caller's `env`, else `inherited`) does not set
/// it. Updates `env_defaults` in place; returns the options added.
pub(super) fn asan_stop_defaults(
    env_defaults: &mut BTreeMap<String, String>,
    env: &HashMap<String, String>,
    inherited: impl Fn(&str) -> Option<String>,
) -> Vec<&'static str> {
    const KEY: &str = "ASAN_OPTIONS";
    let current = env_defaults
        .get(KEY)
        .cloned()
        .or_else(|| env.get(KEY).cloned())
        .or_else(|| inherited(KEY))
        .unwrap_or_default();
    let added: Vec<&'static str> = ["abort_on_error=1", "halt_on_error=1"]
        .into_iter()
        .filter(|o| !sets_option(&current, o.split('=').next().unwrap_or_default()))
        .collect();
    if !added.is_empty() {
        let mut merged = current;
        for o in &added {
            if !merged.is_empty() {
                merged.push(':');
            }
            merged.push_str(o);
        }
        env_defaults.insert(KEY.to_string(), merged);
    }
    added
}

/// `AT_ENTRY` of `pid`'s auxiliary vector: the program's ELF entry point.
fn auxv_entry(pid: i32) -> Option<u64> {
    const AT_ENTRY: u64 = 9;
    let raw = fs::read(format!("/proc/{pid}/auxv")).ok()?;
    raw.chunks_exact(16).find_map(|pair| {
        let key = u64::from_ne_bytes(pair[..8].try_into().unwrap());
        let val = u64::from_ne_bytes(pair[8..].try_into().unwrap());
        (key == AT_ENTRY).then_some(val)
    })
}

/// How [`run_to_entry`] ended.
pub(super) enum Entry {
    /// Stopped at the entry point.
    Reached,
    /// The process ended first (reaped): ASan refused to start, for one.
    Ended(WaitStatus),
}

/// Run a just-launched process (stopped at its exec) to its ELF entry point, so the
/// dynamic loader has mapped its libraries (`libasan.so`) and ASan's preinit has run,
/// and leave it stopped there with the entry byte restored. An exec on the way starts
/// over in the new image; other signals are delivered.
pub(super) fn run_to_entry(pid: Pid) -> Result<Entry> {
    let raw = pid.as_raw();
    'image: for _ in 0..3 {
        let entry = auxv_entry(raw).ok_or_else(|| anyhow!("no AT_ENTRY in /proc/{raw}/auxv"))?;
        let mut original = [0u8; 1];
        read_proc_mem(pid, entry, &mut original)?;
        write_proc_mem(pid, entry, &[0xCC])?;
        let mut deliver = None;
        loop {
            signals::cont(pid, deliver).context("resume to the entry point")?;
            deliver = None;
            match waitpid(pid, Some(WaitPidFlag::__WALL)).context("wait for the entry point")? {
                WaitStatus::Stopped(_, Signal::SIGTRAP) => {
                    let rip = read_user_regs(pid)?.rip;
                    write_proc_mem(pid, entry, &original)?;
                    if rip != entry + 1 {
                        bail!("unexpected SIGTRAP at 0x{rip:x} before the entry point");
                    }
                    set_user_regs(pid, &serde_json::json!({ "rip": entry }))?;
                    return Ok(Entry::Reached);
                }
                WaitStatus::PtraceEvent(_, _, ev) if ev == libc::PTRACE_EVENT_EXEC => {
                    continue 'image;
                }
                WaitStatus::Stopped(_, sig) => deliver = Some(sig),
                status @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => {
                    return Ok(Entry::Ended(status));
                }
                _ => {}
            }
        }
    }
    bail!("target exec'd again and again before its entry point")
}

/// `exit code N` / `killed by SIGX` for a launch error.
pub(super) fn describe_end(status: &WaitStatus) -> String {
    match status {
        WaitStatus::Exited(_, code) => format!("exit code {code}"),
        WaitStatus::Signaled(_, sig, _) => format!("killed by {sig:?}"),
        other => format!("{other:?}"),
    }
}

/// Whether `pc` is in the ASan runtime rather than the program: a `libasan` /
/// `libclang_rt.asan` module, or (static runtimes) a runtime function name.
fn in_asan_runtime(resolver: &crate::symbols::Resolver, pc: u64) -> bool {
    let module = resolver
        .module_of(pc)
        .map(|(path, _, _)| path.rsplit('/').next().unwrap_or_default().to_string())
        .unwrap_or_default();
    if module.starts_with("libasan") || module.starts_with("libclang_rt.asan") {
        return true;
    }
    let label = resolver.label(pc).unwrap_or_default();
    ["__asan", "__interceptor", "__sanitizer", "___interceptor"]
        .iter()
        .any(|p| label.starts_with(p))
}

impl DebugSession {
    /// Plant the internal report breakpoints on the ASan report functions the loaded
    /// modules define: the bad-access one (`__asan::ReportGenericError`, else
    /// `__asan_report_error`), `__asan::ReportDoubleFree` and
    /// `__asan::ReportFreeNotMalloced`; `__sanitizer::Die` only when none of them is
    /// defined. The `sanitizer` field of `launch`'s result.
    pub(super) fn arm_sanitizer(&mut self, detected_by: &str, added: &[&str]) -> Value {
        let mut out = serde_json::json!({
            "tool": "asan",
            "detected_by": detected_by,
            "asan_options_added": added,
        });
        let groups: [&[(&'static str, ReportFn)]; 3] = [
            &[
                ("__asan::ReportGenericError", ReportFn::Generic),
                ("__asan_report_error", ReportFn::Generic),
            ],
            &[("__asan::ReportDoubleFree", ReportFn::DoubleFree)],
            &[("__asan::ReportFreeNotMalloced", ReportFn::FreeNotMalloced)],
        ];
        let mut wanted: Vec<(&'static str, ReportFn, u64)> = Vec::new();
        if let Ok(r) = self.resolver() {
            for group in groups {
                if let Some(found) = group
                    .iter()
                    .find_map(|&(name, kind)| Some((name, kind, r.resolve_str(name).ok()?)))
                {
                    wanted.push(found);
                }
            }
            if wanted.is_empty() {
                if let Ok(addr) = r.resolve_str("__sanitizer::Die") {
                    wanted.push(("__sanitizer::Die", ReportFn::Die, addr));
                }
            }
        }
        if wanted.is_empty() {
            out["armed"] = false.into();
            out["note"] = "no ASan report function (__asan::ReportGenericError, \
                           __asan_report_error, __sanitizer::Die) is defined in the loaded \
                           modules: reports end in SIGABRT without a sanitizer stop"
                .into();
            return out;
        }
        let mut sites = Vec::new();
        let mut errors = Vec::new();
        for (k, (function, report_fn, addr)) in wanted.into_iter().enumerate() {
            let id = u64::MAX - k as u64;
            match self.plant_internal(id, addr) {
                Ok(()) => sites.push((
                    SanitizerSite {
                        id,
                        function,
                        report_fn,
                    },
                    addr,
                )),
                Err(e) => errors.push(format!("{function}: {e:#}")),
            }
        }
        if let Some((first, addr)) = sites.first() {
            out["armed"] = true.into();
            out["report_function"] = first.function.into();
            out["report_function_addr_hex"] = format!("0x{addr:x}").into();
            out["report_functions"] = sites
                .iter()
                .map(|(s, _)| Value::from(s.function))
                .collect::<Vec<_>>()
                .into();
        } else {
            out["armed"] = false.into();
        }
        if !errors.is_empty() {
            out["note"] = format!(
                "could not plant the report breakpoint: {}",
                errors.join("; ")
            )
            .into();
        }
        let sites: Vec<SanitizerSite> = sites.into_iter().map(|(s, _)| s).collect();
        if !sites.is_empty() {
            if let Ok(slot) = self.active_slot_mut() {
                slot.sanitizer = Some(SanitizerHook { sites });
            }
        }
        out
    }

    /// An int3 at `addr` under the internal id `id`, planted as a software breakpoint is.
    fn plant_internal(&mut self, id: u64, addr: u64) -> Result<()> {
        let via = self.mem_pid()?;
        let original = match self.active_slot()?.planted_original(addr) {
            Some(o) => o,
            None => {
                let mut byte = [0u8; 1];
                read_proc_mem(via, addr, &mut byte)?;
                byte[0]
            }
        };
        if !self.int3_lifted() {
            write_proc_mem(via, addr, &[0xCCu8])?;
        }
        self.active_slot_mut()?.breakpoints.insert(
            id,
            Breakpoint {
                id,
                addr,
                original: Some(original),
                hw_slot: None,
                kind: BreakpointKind::Software,
                enabled: true,
                hit_count: 0,
                last_bytes: None,
                condition: None,
                log: false,
                captures: None,
                capture_exprs: None,
                origin: None,
                threads: None,
            },
        );
        self.sync_ir_breakpoints();
        Ok(())
    }

    /// A hit of an internal report breakpoint, as `kind: "sanitizer"`: the bad access
    /// (`type`, `addr`, `size`, `access`, `pc`, `pc_location`) and `frame`, the first
    /// stack frame in the program (the user code, for `frame_locals`). The process is
    /// alive and the report is not printed yet. An agent breakpoint on the same site
    /// stays reported as `breakpoint_id`.
    pub(super) fn sanitizer_stop(&mut self, reason: &mut StopReason, pid: i32) {
        let Some(hook) = self.targets.get(&pid).and_then(|s| s.sanitizer.clone()) else {
            return;
        };
        let hit: Vec<u64> = reason
            .breakpoint_id
            .into_iter()
            .chain(reason.also_hit.iter().flatten().copied())
            .collect();
        let Some(site) = hook.sites.iter().find(|s| hit.contains(&s.id)) else {
            return;
        };
        reason.kind = "sanitizer".into();
        let mut user_ids: Vec<u64> = hit.into_iter().filter(|&i| !is_sanitizer_bp(i)).collect();
        user_ids.sort_unstable();
        reason.breakpoint_id = user_ids.first().copied();
        reason.also_hit = (user_ids.len() > 1).then(|| user_ids[1..].to_vec());
        let tid = reason
            .tid
            .map(Pid::from_raw)
            .unwrap_or_else(|| self.current_tid().unwrap_or(Pid::from_raw(pid)));
        let mut out = serde_json::json!({
            "tool": "asan",
            "report_function": site.function,
        });
        let regs = get_user_regs(tid).unwrap_or(Value::Null);
        let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
        let resolver = self.resolver().ok();
        // The user frame: the one whose pc ASan reports, else the first in the program.
        let mut report_pc = None;
        match site.report_fn {
            ReportFn::Generic => {
                let (pc, addr, size) = (reg("rdi"), reg("rcx"), reg("r9"));
                report_pc = Some(pc);
                out["addr"] = addr.into();
                out["addr_hex"] = format!("0x{addr:x}").into();
                out["size"] = size.into();
                out["access"] = if reg("r8") & 0xff != 0 {
                    "write"
                } else {
                    "read"
                }
                .into();
                out["type"] = asan_bug_type(tid, addr, size).into();
                out["report_text_pending"] = true.into();
            }
            ReportFn::DoubleFree | ReportFn::FreeNotMalloced => {
                let addr = reg("rdi");
                out["type"] = if site.report_fn == ReportFn::DoubleFree {
                    "double-free"
                } else {
                    "bad-free"
                }
                .into();
                out["addr"] = addr.into();
                out["addr_hex"] = format!("0x{addr:x}").into();
                out["access"] = "free".into();
                out["report_text_pending"] = true.into();
            }
            ReportFn::Die => {
                if let Some(cap) = self.output_for(pid) {
                    cap.sync();
                    let text = cap.snapshot(64 * 1024)["stderr"]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    if let Some(parsed) = parse_asan_report(&text) {
                        report_pc = parsed["pc"]
                            .as_str()
                            .and_then(|p| u64::from_str_radix(p.trim_start_matches("0x"), 16).ok());
                        merge(&mut out, parsed);
                    }
                }
                out["report_text_pending"] = false.into();
            }
        }
        if let Some(resolver) = resolver {
            let frame = match report_pc {
                Some(want) => self.find_frame(&resolver, &regs, |pc| pc == want),
                None => self.find_frame(&resolver, &regs, |pc| !in_asan_runtime(&resolver, pc)),
            };
            if let Some((depth, pc)) = frame {
                out["frame"] = depth.into();
                report_pc = Some(pc);
            }
            if let Some(pc) = report_pc {
                out["pc"] = format!("0x{pc:x}").into();
                // A return address: its call is at pc - 1, as ASan symbolizes it.
                out["pc_location"] = resolver.label(pc.saturating_sub(1)).into();
            }
        } else if let Some(pc) = report_pc {
            out["pc"] = format!("0x{pc:x}").into();
        }
        out["note"] = "the process is alive at the bad access, before ASan prints its report; \
                       frame is the user frame for frame_locals; continue prints the report \
                       and ends in SIGABRT (abort_on_error=1), a signal stop with the report \
                       parsed"
            .into();
        reason.sanitizer = Some(out);
    }

    /// The first frame (number and pc) of the thread with registers `regs` whose pc
    /// matches `want`, frame 0 excluded, unwound as `backtrace` does, at most 32 deep.
    fn find_frame(
        &mut self,
        resolver: &crate::symbols::Resolver,
        regs: &Value,
        want: impl Fn(u64) -> bool,
    ) -> Option<(usize, u64)> {
        let via = self.mem_pid().ok()?;
        let shadow = self.breakpoint_shadow();
        let read_u64 = |addr: u64| read_u64_unpatched(via, &shadow, addr);
        let reg = |k: &str| regs.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (mut pc, mut sp, mut bp) = (reg("rip"), reg("rsp"), reg("rbp"));
        for depth in 0..32 {
            if depth > 0 && want(pc) {
                return Some((depth, pc));
            }
            let (ra, new_sp, new_bp, _) =
                unwind_step(resolver, &read_u64, depth, pc, sp, bp).ok()?;
            if ra < 0x1000 || new_sp <= sp {
                return None;
            }
            (pc, sp, bp) = (ra, new_sp, new_bp);
        }
        None
    }

    /// At a SIGABRT stop of an ASan target: the report it printed, parsed
    /// (`type`, `addr`, `access`, `size`, `pc`, `access_stack`, `alloc_stack`,
    /// `free_stack`, `summary`, `report_text`).
    pub(super) fn sanitizer_abort(&self, reason: &mut StopReason, pid: i32) {
        let armed = self
            .targets
            .get(&pid)
            .is_some_and(|s| s.sanitizer.is_some());
        if !armed || reason.kind != "signal" || reason.signal.as_deref() != Some("SIGABRT") {
            return;
        }
        let Some(cap) = self.output_for(pid) else {
            return;
        };
        let text = cap.snapshot(64 * 1024)["stderr"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Some(mut parsed) = parse_asan_report(&text) {
            parsed["tool"] = "asan".into();
            reason.sanitizer = Some(parsed);
        }
    }
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(a), Value::Object(b)) = (into.as_object_mut(), from) {
        a.extend(b);
    }
}

/// ASan's bug type for an access of `size` bytes at `addr`, from its shadow byte, as
/// ASan's `ErrorGeneric` picks it: the second granule for a wide access whose first is
/// addressable, the next one past a partially addressable granule.
fn asan_bug_type(tid: Pid, addr: u64, size: u64) -> &'static str {
    let shadow_at = |a: u64| {
        let mut b = [0u8; 1];
        read_proc_mem(tid, (a >> 3).wrapping_add(ASAN_SHADOW_OFFSET), &mut b).ok()?;
        Some(b[0])
    };
    let mut at = addr;
    let Some(mut s) = shadow_at(at) else {
        return "unknown-crash";
    };
    if s == 0 && size > 8 {
        at += 8;
        s = shadow_at(at).unwrap_or(0);
    }
    if s > 0 && s < 0x80 {
        at += 8;
        s = shadow_at(at).unwrap_or(0);
    }
    shadow_magic_name(s)
}

/// ASan's name for a shadow magic byte (`asan_internal.h`).
pub(super) fn shadow_magic_name(s: u8) -> &'static str {
    match s {
        0xfa | 0xfb => "heap-buffer-overflow",
        0xfd => "heap-use-after-free",
        0xf1 => "stack-buffer-underflow",
        0xf2 | 0xf3 => "stack-buffer-overflow",
        0xf5 => "stack-use-after-return",
        0xf8 => "stack-use-after-scope",
        0xf9 => "global-buffer-overflow",
        0xf6 => "initialization-order-fiasco",
        0xf7 => "use-after-poison",
        0xfc => "container-overflow",
        0xca | 0xcb => "dynamic-stack-buffer-overflow",
        0xbb => "intra-object-overflow",
        0xac => "use-after-poison",
        _ => "unknown-crash",
    }
}

/// The `0x...` word after `key ` in `line`, if any.
fn hex_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let at = line.find(key)? + key.len();
    let word = line[at..].split_whitespace().next()?;
    (word.starts_with("0x") && word.len() > 2).then_some(word)
}

/// `(type, addr_hex?, pc_hex?)` of a `...ERROR: AddressSanitizer: <type> on address
/// <addr> at pc <pc> ...` line.
/// `attempting double-free on <addr>` is `double-free`, `attempting free on address
/// which was not malloc()-ed: <addr>` is `bad-free`, as in ASan's summary line.
fn error_line(line: &str) -> Option<(&str, Option<&str>, Option<&str>)> {
    let at = line.find("ERROR: AddressSanitizer: ")? + "ERROR: AddressSanitizer: ".len();
    let rest = &line[at..];
    if rest.starts_with("attempting double-free") {
        return Some(("double-free", hex_after(line, "double-free on "), None));
    }
    if rest.starts_with("attempting free on address which was not malloc()-ed") {
        return Some(("bad-free", hex_after(line, "malloc()-ed: "), None));
    }
    let kind = rest.split_whitespace().next()?;
    Some((
        kind,
        hex_after(line, "address "),
        hex_after(line, " at pc "),
    ))
}

/// `(access, size, addr_hex)` of a `READ of size 8 at 0x... thread T0` line.
fn access_line(line: &str) -> Option<(&'static str, u64, &str)> {
    let (access, rest) = if let Some(r) = line.strip_prefix("READ of size ") {
        ("read", r)
    } else {
        ("write", line.strip_prefix("WRITE of size ")?)
    };
    let mut words = rest.split_whitespace();
    let size = words.next()?.parse().ok()?;
    (words.next()? == "at").then_some(())?;
    Some((access, size, words.next()?))
}

/// `(frame, pc_hex, location)` of a `    #1 0x5555... in main /p/uaf.c:8` line.
fn frame_line(line: &str) -> Option<(u64, &str, &str)> {
    let rest = line.trim_start().strip_prefix('#')?;
    let (n, rest) = rest.split_once(' ')?;
    let (pc, rest) = rest.split_once(' ')?;
    let location = rest.strip_prefix("in ").unwrap_or(rest).trim();
    pc.starts_with("0x").then_some(())?;
    Some((n.parse().ok()?, pc, location))
}

/// The last ASan report in `text`: `type`, `addr`, `pc`, `access`, `size`,
/// `access_stack`, `free_stack`, `alloc_stack` (each `[{frame, pc, location}]`, present
/// when the report has it), `summary` and `report_text` (from its `ERROR:` line).
pub(super) fn parse_asan_report(text: &str) -> Option<Value> {
    let start = text.rfind("ERROR: AddressSanitizer:")?;
    // From the start of that line (`==pid==ERROR: ...`).
    let start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let report = &text[start..];
    let mut lines = report.lines();
    let head = lines.next()?;
    let (kind, addr, pc) = error_line(head)?;
    let mut out = serde_json::json!({ "type": kind });
    if let Some(a) = addr {
        out["addr_hex"] = a.into();
    }
    if let Some(p) = pc {
        out["pc"] = p.into();
    }
    // A free report's first stack is the bad `free` call's.
    let mut section: Option<&'static str> =
        matches!(kind, "double-free" | "bad-free").then_some("access_stack");
    let mut stacks: BTreeMap<&'static str, Vec<Value>> = BTreeMap::new();
    for line in lines {
        if let Some((access, size, addr)) = access_line(line) {
            out["access"] = access.into();
            out["size"] = size.into();
            out["addr_hex"] = addr.into();
            section = Some("access_stack");
            continue;
        }
        if line.contains("freed by thread") {
            section = Some("free_stack");
            continue;
        }
        if line.contains("allocated by thread") {
            section = Some("alloc_stack");
            continue;
        }
        if let Some(rest) = line.strip_prefix("SUMMARY: AddressSanitizer: ") {
            out["summary"] = rest.trim().into();
            break;
        }
        match (section, frame_line(line)) {
            (Some(name), Some((frame, pc, location))) => {
                stacks.entry(name).or_default().push(serde_json::json!({
                    "frame": frame,
                    "pc": pc,
                    "location": location,
                }))
            }
            (Some(_), None) if line.trim().is_empty() => section = None,
            _ => {}
        }
    }
    for (name, frames) in stacks {
        out[name] = frames.into();
    }
    let end = report
        .find("SUMMARY: AddressSanitizer:")
        .and_then(|i| report[i..].find('\n').map(|j| i + j))
        .unwrap_or(report.len());
    out["report_text"] = report[..end].into();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UAF: &str = "noise\n=================================================================\n\
==42==ERROR: AddressSanitizer: heap-use-after-free on address 0x602000000010 at pc 0x55555555528e bp 0x7fffffffe3f0 sp 0x7fffffffe3e8\n\
WRITE of size 8 at 0x602000000010 thread T0\n\
    #0 0x55555555528d in main /p/uaf.c:9\n\
    #1 0x7ffff7829d8f in __libc_start_call_main ../sysdeps/nptl/libc_start_call_main.h:58\n\
\n\
0x602000000010 is located 0 bytes inside of 8-byte region [0x602000000010,0x602000000018)\n\
freed by thread T0 here:\n\
    #0 0x7ffff7cb4537 in __interceptor_free ../../../../src/libsanitizer/asan/asan_malloc_linux.cpp:52\n\
    #1 0x555555555259 in main /p/uaf.c:8\n\
\n\
previously allocated by thread T0 here:\n\
    #0 0x7ffff7cb5887 in __interceptor_malloc ../../../../src/libsanitizer/asan/asan_malloc_linux.cpp:69\n\
    #1 0x55555555524d in main /p/uaf.c:7\n\
\n\
SUMMARY: AddressSanitizer: heap-use-after-free /p/uaf.c:9 in main\n\
Shadow bytes around the buggy address:\n";

    #[test]
    fn asan_report_text_is_parsed() {
        let r = parse_asan_report(UAF).unwrap();
        assert_eq!(r["type"], "heap-use-after-free");
        assert_eq!(r["addr_hex"], "0x602000000010");
        assert_eq!(r["pc"], "0x55555555528e");
        assert_eq!(r["access"], "write");
        assert_eq!(r["size"], 8);
        assert_eq!(r["access_stack"][0]["location"], "main /p/uaf.c:9");
        assert_eq!(r["free_stack"][1]["location"], "main /p/uaf.c:8");
        assert_eq!(r["alloc_stack"][1]["location"], "main /p/uaf.c:7");
        assert_eq!(r["alloc_stack"][0]["frame"], 0);
        assert_eq!(r["summary"], "heap-use-after-free /p/uaf.c:9 in main");
        let text = r["report_text"].as_str().unwrap();
        assert!(text.starts_with("==42==ERROR"), "{text}");
        assert!(text.ends_with("in main"), "{text}");
        assert!(parse_asan_report("no report here").is_none());
    }

    #[test]
    fn free_reports_name_their_type_and_address() {
        let df = "==7==ERROR: AddressSanitizer: attempting double-free on 0x602000000010 in thread T0:\n\
    #0 0x7ffff7cb4537 in __interceptor_free asan_malloc_linux.cpp:52\n\
    #1 0x401186 in main /p/df.c:6\n\
\n\
SUMMARY: AddressSanitizer: double-free asan_malloc_linux.cpp:52 in __interceptor_free\n";
        let r = parse_asan_report(df).unwrap();
        assert_eq!(r["type"], "double-free", "{r}");
        assert_eq!(r["addr_hex"], "0x602000000010", "{r}");
        assert_eq!(r["access_stack"][1]["location"], "main /p/df.c:6", "{r}");
        let bf = "==7==ERROR: AddressSanitizer: attempting free on address which was not malloc()-ed: 0x7fffffffe3a0 in thread T0\n";
        let r = parse_asan_report(bf).unwrap();
        assert_eq!(r["type"], "bad-free", "{r}");
        assert_eq!(r["addr_hex"], "0x7fffffffe3a0", "{r}");
    }

    #[test]
    fn asan_stop_defaults_keep_the_callers_keys() {
        let none = |_: &str| None;
        let mut d = BTreeMap::from([("ASAN_OPTIONS".to_string(), "detect_leaks=0".to_string())]);
        let added = asan_stop_defaults(&mut d, &HashMap::new(), none);
        assert_eq!(added, ["abort_on_error=1", "halt_on_error=1"]);
        assert_eq!(
            d["ASAN_OPTIONS"],
            "detect_leaks=0:abort_on_error=1:halt_on_error=1"
        );
        // The caller set abort_on_error: only halt_on_error is added, after its value.
        let env = HashMap::from([(
            "ASAN_OPTIONS".to_string(),
            "abort_on_error=0,detect_leaks=0".to_string(),
        )]);
        let mut d = BTreeMap::new();
        assert_eq!(asan_stop_defaults(&mut d, &env, none), ["halt_on_error=1"]);
        assert_eq!(
            d["ASAN_OPTIONS"],
            "abort_on_error=0,detect_leaks=0:halt_on_error=1"
        );
        // Both set (inherited): nothing changes.
        let inherited =
            |k: &str| (k == "ASAN_OPTIONS").then(|| "halt_on_error=0 abort_on_error=1".into());
        let mut d = BTreeMap::new();
        assert!(asan_stop_defaults(&mut d, &HashMap::new(), inherited).is_empty());
        assert!(d.is_empty());
        assert!(!sets_option("xabort_on_error=1", "abort_on_error"));
    }

    #[test]
    fn shadow_magic_bytes_name_the_bug() {
        assert_eq!(shadow_magic_name(0xfd), "heap-use-after-free");
        assert_eq!(shadow_magic_name(0xfa), "heap-buffer-overflow");
        assert_eq!(shadow_magic_name(0xf2), "stack-buffer-overflow");
        assert_eq!(shadow_magic_name(0xf9), "global-buffer-overflow");
        assert_eq!(shadow_magic_name(0x00), "unknown-crash");
    }
}
