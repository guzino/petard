// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory guards, enforced (#503).
//!
//! Guards are IR constraints with a `memory` block (`apply_constraint` for the agent,
//! `POST /api/constraints` for a person), keyed by target `pid:N`. This module makes
//! them bind:
//!
//! - `no_agent_write`: an agent memory write (`write_memory`, by bytes or by field, and
//!   every tool that writes through `write_memory_for_op`) that reaches a guarded byte is
//!   refused before anything is written, with a `guarded` error naming the guard; nothing
//!   reaches the ledger. Writes next to the range go through. A write reaches a guarded
//!   byte (#845) when it shares one by address in the guarded target, by address in
//!   another target that shares its address space (`clone(CLONE_VM)`, told by
//!   `kcmp(KCMP_VM)`), or through another mapping of the same file pages (a `MAP_SHARED`
//!   memfd, shm or file mapped twice, told by device, inode and file offset). What
//!   cannot be told is refused, saying why. A guarded `MAP_PRIVATE` view counts as the
//!   file's even after copy-on-write: the program can drop its copy and read the file
//!   page again, so writes through other views of the file stay refused (#850). A guard
//!   binds whoever set it: the agent cannot move, drop or retire one (`ir.rs`), only a
//!   person can, over HTTP.
//! - Software breakpoints: an int3 in a guarded range is refused unless it lands in code
//!   (#845, #850): a mapping that is executable and not writable, inside a sized function
//!   symbol. In data it would change what the program reads, and RWX memory (a JIT
//!   buffer, data the program made executable) and executable bytes outside any function
//!   are not taken for code; a hardware breakpoint writes nothing there. One in guarded
//!   code is allowed and listed: `list_memory_guards` shows `petard_int3_sites` per guard.
//!   Applying a guard over Petard int3s already planted in data warns
//!   (`petard_int3_in_data`): the guard does not lift them. Removing an int3 restores the
//!   saved byte only while the site still holds 0xCC, so it never undoes a later program
//!   write.
//! - `value_eq`, `value_in`, `invariant`: checked at every stop handed back to the
//!   agent, never on auto-resumed hits, so `continue` over log breakpoints stays fast. A
//!   failed check is a `stop_reason.guard_violations` row and a `violates` IR edge from
//!   the guard to the process. A person's guards are all checked, first (#845, #850);
//!   the agent's are checked after them, at most [`MAX_CHECKS`] per stop, and the ones
//!   left out are named (`guard_checks_skipped_keys`). Each has at most [`MAX_VALUES`]
//!   expressions, each bounded by the evaluator's load cap.
//!
//! An exec makes a target's guards stale: they name the old image's memory. Their value
//! checks stop; `no_agent_write` keeps refusing (failing closed: a person retires it). An
//! exit makes them stale for good: a later process that reuses the pid is not bound by
//! them. Both are listed once, on the next stop handed back to the agent, in
//! `guards_stale`. Staleness belongs to the target the guard named when it went stale:
//! applying the guard again (for a new pid, or after the exec) makes it bind (#845).

use super::*;
use std::collections::HashSet;

/// At most this many of the agent's value guards are checked per stop; the rest are
/// counted.
const MAX_CHECKS: usize = 32;
/// At most this many skipped guards are named on a stop.
const MAX_SKIPPED_KEYS: usize = 64;
/// `value_in` takes at most this many values.
const MAX_VALUES: usize = 16;
/// `observed_hex` shows at most this many bytes of the range.
const OBSERVED_BYTES: usize = 64;
/// JSON-RPC code of a `guarded` refusal, next to `target_running`'s -32001.
pub const GUARDED_CODE: i64 = -32002;
/// `kcmp` type comparing two processes' address spaces.
const KCMP_VM: libc::c_long = 1;

/// A write refused by a `no_agent_write` guard. `data` is the structured error:
/// `{error: "guarded", tool, guard_id, key, rule, author, range, write, via, guards}`.
#[derive(Debug)]
pub struct GuardedWrite {
    pub message: String,
    pub data: Value,
}

impl std::fmt::Display for GuardedWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GuardedWrite {}

/// Why a guard went stale, and for which target.
struct Stale {
    why: &'static str,
    /// The guard's `target_id` then: applied again for another target, it binds.
    target_id: String,
}

/// What the session knows about guards beyond the IR: which went stale and why, what the
/// next stop still has to say, and which guards' checks already failed to evaluate.
#[derive(Default)]
pub(super) struct GuardStore {
    /// Guard node id -> why and for which target it went stale (`exec` or `exited`).
    stale: HashMap<String, Stale>,
    /// Guards gone stale, by pid, for the next stop's `guards_stale`.
    notices: HashMap<i32, Vec<Value>>,
    /// Guards whose check could not be evaluated, reported once.
    errored: HashSet<String>,
    /// Breakpoints a step-off did not re-plant in guarded memory that is no longer
    /// code, for the next stop's `breakpoint_disabled` (#850).
    disabled: HashMap<i32, Vec<Value>>,
    /// The [`Int3Gate`] a step-off's re-plant check just built, by pid: the plant pass
    /// that follows it in the same resume, with no target code run in between, reuses
    /// it instead of reading the maps again (#880). Cleared before each step-off.
    fresh_gate: Option<(i32, Option<Int3Gate>)>,
    /// Guarded pages Petard planted int3 into, by `(pid, page)`: their bytes when a site
    /// was first planted there, the evidence of who wrote the page since (#880).
    snapshots: HashMap<(i32, u64), PageSnap>,
    /// Sites `(pid, page, addr)` first planted during the current pass, snapshot when it
    /// ends. A re-plant of a site the page's copy already has adds nothing.
    snap_pending: Vec<(i32, u64, u64)>,
    /// Disabled breakpoints `(pid, id)` whose site was left as the program has it (#880),
    /// with what a trap there is. The verdict is final for the breakpoint: no later pass
    /// asks again (Petard's own step-off writes would blur the evidence), until the
    /// breakpoint is removed or its image replaced.
    left: HashMap<(i32, u64), LeftSite>,
}

/// What a trap at a site left as the program has it is (#880).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum LeftSite {
    /// The 0xCC may be Petard's: the trap is this breakpoint's hit, stepped over with the
    /// original byte, and the 0xCC goes back after.
    StepOver,
    /// The program wrote the site's 0xCC itself: the trap is the program's, its SIGTRAP
    /// is delivered to it.
    Program,
}

/// A guarded page as Petard left it when it first planted a site there (#880).
struct PageSnap {
    bytes: Vec<u8>,
    /// The sites planted when the copy was taken.
    sites: Vec<u64>,
    /// The process's soft-dirty bits were cleared right after: a set bit since is a write
    /// by the program, unless Petard wrote the page again ([`petard_touched`]).
    soft_dirty_clean: bool,
}

const PAGE: u64 = 4096;

/// Pages Petard wrote since the last soft-dirty clear of a plant pass, as `(task written
/// through, page)`, while any guarded page is watched: their soft-dirty bit tells nothing
/// of the program. Per address space: a page of one target says nothing of another's.
static PETARD_TOUCHED: std::sync::Mutex<Vec<(i32, u64)>> = std::sync::Mutex::new(Vec::new());
static WATCH_TOUCHES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tests only: soft-dirty clears made by plant passes (#880).
#[cfg(test)]
static INT3_CLEARS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tests only: how many soft-dirty clears plant passes made so far.
#[cfg(test)]
pub(crate) fn int3_soft_dirty_clears() -> u64 {
    INT3_CLEARS.load(std::sync::atomic::Ordering::Relaxed)
}

fn touched_list() -> std::sync::MutexGuard<'static, Vec<(i32, u64)>> {
    PETARD_TOUCHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Every Petard write into a target through task `tid` ([`write_proc_mem`]): marks its
/// pages touched.
pub(super) fn note_petard_write(tid: i32, addr: u64, len: usize) {
    if len == 0 || !WATCH_TOUCHES.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let mut touched = touched_list();
    let last = addr.saturating_add(len as u64 - 1) & !(PAGE - 1);
    let mut page = addr & !(PAGE - 1);
    loop {
        if !touched.contains(&(tid, page)) {
            touched.push((tid, page));
        }
        if page >= last {
            break;
        }
        page += PAGE;
    }
}

/// Whether task `tid` writes into the address space of process `pid`. A task that cannot
/// be compared (gone) counts as the same, so its writes are never taken for no write.
fn writes_into(tid: i32, pid: i32) -> bool {
    tid == pid || same_mm(tid, pid).unwrap_or(true)
}

/// Whether Petard wrote `page` of process `pid` (its address space) since the last clear.
fn petard_touched(pid: i32, page: u64) -> bool {
    touched_list()
        .iter()
        .any(|&(tid, p)| p == page && writes_into(tid, pid))
}

/// Whether thread `tid` catches SIGTRAP: bit 5 (signal 5) of `SigCgt` in its status.
/// Unreadable counts as not caught.
fn catches_sigtrap(tid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{tid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("SigCgt:"))
                .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
        })
        .is_some_and(|mask| mask & (1 << (libc::SIGTRAP - 1)) != 0)
}

/// Who wrote a guarded page since Petard planted int3 there (#880).
enum PageWriter {
    /// Petard alone, proven: its int3 can be taken out.
    Petard(&'static str),
    /// The program wrote the page with the bytes already there, the site's 0xCC
    /// included: that 0xCC is taken for the program's own.
    ProgramSite(&'static str),
    /// The program wrote other bytes of the page, or it cannot be told (which counts as
    /// the program's): the bytes stay, and the site's 0xCC may still be Petard's.
    Program(&'static str),
}

impl GuardStore {
    /// Forget the gate of an earlier step-off: target code may have run since.
    pub(super) fn clear_fresh_gate(&mut self) {
        self.fresh_gate = None;
    }

    /// The gate a step-off built for `pid` since [`Self::clear_fresh_gate`], if any.
    pub(super) fn take_fresh_gate(&mut self, pid: i32) -> Option<Option<Int3Gate>> {
        self.fresh_gate
            .take()
            .filter(|(p, _)| *p == pid)
            .map(|(_, g)| g)
    }

    /// Why guard `g` (an `active_memory_guards` row) is stale, if it is: only for the
    /// target it named when it went stale.
    fn stale_why(&self, g: &Value) -> Option<&'static str> {
        let id = g["id"].as_str().unwrap_or_default();
        self.stale
            .get(id)
            .filter(|s| g["target_id"].as_str() == Some(s.target_id.as_str()))
            .map(|s| s.why)
    }

    /// Guard `id` was applied (again) by the agent or a person: it binds its target as
    /// named now (#845).
    pub(super) fn applied(&mut self, id: &str) {
        self.stale.remove(id);
        self.errored.remove(id);
    }

    /// Whether guard `id` of `target_id` went stale because its process exited.
    fn exited(&self, id: &str, target_id: &str) -> bool {
        self.stale
            .get(id)
            .is_some_and(|s| s.why == "exited" && s.target_id == target_id)
    }
}

/// The write guards an int3 plant pass in target `pid` must respect, read once per pass
/// (#880): which sites need the full [`DebugSession::write_guard_hits`] check. A site
/// outside every one of the target's own guarded ranges and outside its shared
/// file-backed mappings cannot reach a guard, unless another target has guards (shared
/// address spaces): then every site is checked in full.
#[derive(Clone)]
pub(super) struct Int3Gate {
    /// The target's own guarded ranges, `(addr, len)`.
    own: Vec<(u64, u64)>,
    /// A guard of another target exists, or the target's maps could not be read.
    check_all: bool,
    /// The target's `MAP_SHARED` file-backed mappings `[start, end)`: a write there can
    /// reach another view of the same file pages.
    shared_files: Vec<(u64, u64)>,
    /// Sites the step-off that built this gate found still in code: with no target code
    /// run since, the plant pass after it need not check them again (#880).
    checked_ok: Vec<u64>,
}

impl Int3Gate {
    /// Whether `addr` is in one of the target's own guarded ranges.
    fn in_own(&self, addr: u64) -> bool {
        self.own.iter().any(|&(a, n)| overlaps(addr, 1, a, n))
    }

    fn needs_check(&self, addr: u64) -> bool {
        self.check_all
            || self.own.iter().any(|&(a, n)| overlaps(addr, 1, a, n))
            || self
                .shared_files
                .iter()
                .any(|&(s, e)| s <= addr && addr < e)
    }
}

fn range_of(g: &Value) -> (u64, u64) {
    (
        g["addr"].as_u64().unwrap_or(0),
        g["len"].as_u64().unwrap_or(0),
    )
}

fn hex(v: u64) -> String {
    format!("0x{v:x}")
}

fn pid_of(g: &Value) -> Option<i32> {
    g["target_id"]
        .as_str()
        .and_then(|t| t.strip_prefix("pid:"))
        .and_then(|p| p.parse().ok())
}

/// Whether `[a, a + alen)` and `[b, b + blen)` share a byte (no wrap at the top).
fn overlaps(a: u64, alen: u64, b: u64, blen: u64) -> bool {
    crate::ir::MemoryConstraintSpec {
        target_id: String::new(),
        addr: b,
        len: blen,
        rule: String::new(),
        expr: None,
        region: None,
    }
    .overlaps(a, alen)
}

/// Whether two processes share one address space: `kcmp(KCMP_VM)`.
fn same_mm(a: i32, b: i32) -> std::result::Result<bool, String> {
    // SAFETY: kcmp takes two pids, a type and two unused indices; it reads nothing of ours.
    let r = unsafe { libc::syscall(libc::SYS_kcmp, a, b, KCMP_VM, 0usize, 0usize) };
    if r == 0 {
        Ok(true)
    } else if r > 0 {
        Ok(false)
    } else {
        Err(format!("kcmp: {}", std::io::Error::last_os_error()))
    }
}

/// The file pages `[addr, addr + len)` covers in `maps`: `(dev, inode, offset, len)` per
/// file-backed mapping, keeping only shared (`s`) ones when `shared_only`.
fn file_spans(
    maps: &[memory::MemRegion],
    addr: u64,
    len: u64,
    shared_only: bool,
) -> Vec<(String, u64, u64, u64)> {
    maps.iter()
        .filter(|m| m.inode != 0)
        .filter(|m| !shared_only || m.perms.as_bytes().get(3) == Some(&b's'))
        .filter(|m| overlaps(m.start, m.end - m.start, addr, len))
        .map(|m| {
            let s = addr.max(m.start);
            let e = addr.saturating_add(len).min(m.end);
            (m.dev.clone(), m.inode, m.offset + (s - m.start), e - s)
        })
        .collect()
}

/// `value_in`'s values: `expr` split at top-level commas (not inside parentheses or a
/// string literal).
fn split_values(expr: &str) -> Vec<&str> {
    let (mut depth, mut quoted, mut start) = (0i32, false, 0usize);
    let mut out = Vec::new();
    for (i, c) in expr.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                out.push(expr[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(expr[start..].trim());
    out
}

/// The range read as an unsigned little-endian integer (`value_eq` and `value_in`).
fn le_value(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .rev()
        .fold(0u64, |acc, &b| (acc << 8) | u64::from(b))
}

/// `v` cut to the width of a `len`-byte range.
fn truncate(v: u64, len: usize) -> u64 {
    if len >= 8 {
        v
    } else {
        v & ((1u64 << (len * 8)) - 1)
    }
}

/// The value guards to check at a stop: every one of a person's, first, then at most
/// [`MAX_CHECKS`] of the agent's (#850). Also the keys of those left out (the agent's
/// only), in key order.
fn checks_in_order(mut checks: Vec<Value>) -> (Vec<Value>, Vec<String>) {
    checks.sort_by_key(|g| g["author"] != "human");
    let humans = checks.iter().filter(|g| g["author"] == "human").count();
    let mut agents: Vec<Value> = checks.split_off(humans);
    let left_out = agents.split_off(agents.len().min(MAX_CHECKS));
    checks.extend(agents);
    let skipped = left_out
        .iter()
        .map(|g| g["key"].as_str().unwrap_or_default().to_string())
        .collect();
    (checks, skipped)
}

/// How a write reaches a guard, for the refusal message: ` by <via>`, or a reach that
/// could not be told on its own (`: cannot tell ...`, #850).
fn reach(via: &str) -> String {
    if via.starts_with("cannot") {
        format!(": {via}")
    } else {
        format!(" by {via}")
    }
}

impl DebugSession {
    /// Every active `no_agent_write` guard that a write of `len` bytes at `addr` into
    /// target `pid` reaches, with how (#845): by address in that target, by address in
    /// a guarded target that shares its address space, or through the same file pages.
    /// A guard whose reach cannot be told is listed too, saying why (fail closed).
    fn write_guard_hits(&self, pid: i32, addr: u64, len: u64) -> Vec<(Value, String)> {
        let guards: Vec<Value> = self
            .ir
            .active_memory_guards(None)
            .into_iter()
            .filter(|g| g["rule"] == "no_agent_write")
            .filter(|g| self.guards.stale_why(g) != Some("exited"))
            .collect();
        if guards.is_empty() || len == 0 {
            return Vec::new();
        }
        // The writer's shared file-backed pages: read once, only when guards exist.
        let mine = memory::read_regions(pid);
        let written = match &mine {
            Ok(maps) => Ok(file_spans(maps, addr, len, true)),
            Err(e) => Err(format!("{e:#}")),
        };
        let mut theirs: HashMap<i32, Option<Vec<memory::MemRegion>>> = HashMap::new();
        // By address in the target itself.
        let mut hits: Vec<(Value, String)> = self
            .ir
            .write_guards_hit(&memory::target_id(pid), addr, len)
            .into_iter()
            .filter(|g| self.guards.stale_why(g) != Some("exited"))
            .map(|g| (g, "address".to_string()))
            .collect();
        for g in guards {
            let Some(gpid) = pid_of(&g) else {
                continue;
            };
            let (gaddr, glen) = range_of(&g);
            let by_addr = overlaps(addr, len, gaddr, glen);
            if gpid == pid && by_addr {
                // Already listed by the IR's own lookup above.
                continue;
            }
            if gpid != pid && by_addr {
                match same_mm(pid, gpid) {
                    Ok(true) => {
                        hits.push((
                            g,
                            format!("address: pid {pid} shares the address space of pid {gpid}"),
                        ));
                        continue;
                    }
                    Ok(false) => {}
                    // The guarded process is gone: nothing of it to reach.
                    Err(_) if !process_alive(Pid::from_raw(gpid)) => {}
                    Err(why) => {
                        hits.push((
                            g,
                            format!(
                                "cannot tell whether pid {pid} shares the address space of guarded pid {gpid} ({why})"
                            ),
                        ));
                        continue;
                    }
                }
            }
            let spans = match &written {
                Ok(s) if s.is_empty() => continue,
                Ok(s) => s,
                Err(why) => {
                    hits.push((
                        g,
                        format!("cannot read the maps of pid {pid} to tell which file pages the write reaches ({why})"),
                    ));
                    continue;
                }
            };
            let maps = theirs
                .entry(gpid)
                .or_insert_with(|| memory::read_regions(gpid).ok());
            let Some(maps) = maps else {
                continue;
            };
            // A `MAP_PRIVATE` guarded view counts as the file's even where the program
            // wrote it since (copy-on-write): it can drop its copy (`MADV_DONTNEED`, or
            // unmap and map again) and read the file page again, so a write through
            // another view could reach it (#850).
            let reaches = |guarded: &[(String, u64, u64, u64)]| {
                spans
                    .iter()
                    .find(|(dev, ino, off, n)| {
                        guarded.iter().any(|(gdev, gino, goff, gn)| {
                            dev == gdev && ino == gino && overlaps(*off, *n, *goff, *gn)
                        })
                    })
                    .cloned()
            };
            if let Some((dev, ino, off, _)) = reaches(&file_spans(maps, gaddr, glen, false)) {
                let pages = format!(
                    "the same file pages (dev {dev}, inode {ino}, offset 0x{off:x}) as the guarded range of pid {gpid}"
                );
                let via = match reaches(&file_spans(maps, gaddr, glen, true)) {
                    Some(_) => pages,
                    None => format!(
                        "{pages}, which is a private mapping of this file; a write through another view could reach it"
                    ),
                };
                hits.push((g, via));
            }
        }
        hits
    }

    /// Refuse an agent write of `len` bytes at `addr` into `pid` that reaches a byte of
    /// an active `no_agent_write` guard ([`Self::write_guard_hits`]). Called before
    /// anything is written.
    pub(super) fn refuse_guarded_write(
        &self,
        pid: i32,
        addr: u64,
        len: usize,
        tool: &str,
    ) -> Result<()> {
        let hits = self.write_guard_hits(pid, addr, len as u64);
        self.guarded_error(hits, addr, len, tool, None)
    }

    /// Whether an int3 at `addr` of `pid` lands in code (#850): in a mapping that is
    /// executable and not writable, inside a sized function symbol. Else why not.
    fn int3_in_code(&mut self, pid: i32, addr: u64) -> std::result::Result<(), &'static str> {
        let maps = memory::read_regions(pid).map_err(|_| "no mapping shows it is code")?;
        let m = maps
            .iter()
            .find(|m| m.start <= addr && addr < m.end)
            .ok_or("no mapping shows it is code")?;
        let perms = m.perms.as_bytes();
        if perms.get(2) != Some(&b'x') {
            return Err("it is not code");
        }
        if perms.get(1) == Some(&b'w') {
            return Err(
                "it is writable and executable memory (a JIT buffer or data made executable), \
                 not taken for code; a hardware breakpoint writes nothing there",
            );
        }
        // Symbols are the active target's: another target's int3 is not taken for code.
        let active = self.require_pid().ok().map(Pid::as_raw) == Some(pid);
        let in_function = active
            .then(|| self.resolver_in(&maps).ok())
            .flatten()
            .and_then(|r| r.function_bounds(addr))
            .is_some_and(|(start, size)| addr >= start && addr - start < size);
        if !in_function {
            return Err(
                "it is executable but inside no function symbol, so not taken for code; a \
                 hardware breakpoint writes nothing there",
            );
        }
        Ok(())
    }

    /// Refuse a software breakpoint at `addr` in `pid` inside a `no_agent_write` range
    /// unless it lands in code ([`Self::int3_in_code`], #845, #850): an int3 in data
    /// changes what the program reads. In code it is allowed, and listed by
    /// `list_memory_guards`.
    pub(super) fn refuse_guarded_int3(&mut self, pid: i32, addr: u64, tool: &str) -> Result<()> {
        let hits = self.write_guard_hits(pid, addr, 1);
        if hits.is_empty() {
            return Ok(());
        }
        let Err(not_code) = self.int3_in_code(pid, addr) else {
            return Ok(());
        };
        let why = format!("a software breakpoint writes 0xCC there, and {not_code}");
        self.guarded_error(hits, addr, 1, tool, Some(&why))
    }

    /// Whether a step-off may put int3 back on breakpoint `bp_id` at `addr` of the active
    /// target (#850): in a `no_agent_write` range it must still land in code, as when it
    /// was set ([`Self::int3_in_code`]); the program may have made the page writable
    /// since (`mprotect` to RWX). If not, the breakpoint is disabled, its original byte
    /// left in place, and the next stop names it in `breakpoint_disabled`.
    pub(super) fn guard_allows_replant(&mut self, bp_id: u64, addr: u64) -> bool {
        let Ok(pid) = self.require_pid().map(Pid::as_raw) else {
            return true;
        };
        // A site left as the program has it (#880): the step-off over its hit puts back
        // the 0xCC that was there, and the breakpoint stays disabled.
        if self.guards.left.contains_key(&(pid, bp_id)) {
            if let Some(bp) = self
                .active_slot_mut()
                .ok()
                .and_then(|slot| slot.breakpoints.get_mut(&bp_id))
            {
                bp.enabled = false;
            }
            return true;
        }
        let gate = self.int3_gate(pid);
        self.guards.fresh_gate = Some((pid, gate.clone()));
        let Some(gate) = gate else {
            return true;
        };
        let Some(not_code) = self.int3_refusal(&gate, pid, addr) else {
            if let Some((_, Some(fresh))) = self.guards.fresh_gate.as_mut() {
                fresh.checked_ok.push(addr);
            }
            return true;
        };
        if let Some(bp) = self
            .active_slot_mut()
            .ok()
            .and_then(|slot| slot.breakpoints.get_mut(&bp_id))
        {
            bp.enabled = false;
        }
        self.guards
            .disabled
            .entry(pid)
            .or_default()
            .push(serde_json::json!({
                "id": bp_id,
                "addr_hex": hex(addr),
                "why": format!(
                    "in memory guarded by no_agent_write, and {not_code}; not re-planted, the \
                     original byte stays. Use kind: hardware to stop there"
                ),
            }));
        false
    }

    /// The [`Int3Gate`] of target `pid` for one plant pass: `None` when no
    /// `no_agent_write` guard is active anywhere, so nothing needs checking. One cheap
    /// scan of the guards and, with guards of this target, one read of its maps.
    pub(super) fn int3_gate(&self, pid: i32) -> Option<Int3Gate> {
        let target = memory::target_id(pid);
        let mut own = Vec::new();
        let mut check_all = false;
        let mut any = false;
        for (id, t, addr, len) in self.ir.write_guard_ranges() {
            if self.guards.exited(id, t) {
                continue;
            }
            any = true;
            if t == target {
                own.push((addr, len));
            } else {
                check_all = true;
            }
        }
        if !any {
            return None;
        }
        let mut shared_files = Vec::new();
        if !check_all {
            match memory::read_regions(pid) {
                Ok(maps) => shared_files.extend(
                    maps.iter()
                        .filter(|m| m.inode != 0 && m.perms.as_bytes().get(3) == Some(&b's'))
                        .map(|m| (m.start, m.end)),
                ),
                Err(_) => check_all = true,
            }
        }
        Some(Int3Gate {
            own,
            check_all,
            shared_files,
            checked_ok: Vec::new(),
        })
    }

    /// Why an int3 at `addr` of the active target `pid` may not go back (#850, #880):
    /// it is in a `no_agent_write` range and no longer lands in code
    /// ([`Self::int3_in_code`]). `None` when it may.
    fn int3_refusal(&mut self, gate: &Int3Gate, pid: i32, addr: u64) -> Option<&'static str> {
        if !gate.needs_check(addr)
            || gate.checked_ok.contains(&addr)
            || self.write_guard_hits(pid, addr, 1).is_empty()
        {
            return None;
        }
        self.int3_in_code(pid, addr).err()
    }

    /// The one path that puts int3 back on user breakpoint `bp_id` at `addr` of the
    /// active target outside a step-off (#878): `force_return`, a step-off's fault, the
    /// plant passes before `continue` and `step`, the end of a vfork. `gate` is the
    /// pass's [`Int3Gate`] (`None`: no write guard anywhere). In a `no_agent_write` range
    /// it must still land in code ([`Self::int3_in_code`]); if not, the breakpoint is
    /// disabled, the next stop lists it in `breakpoint_disabled`, and what is at the site
    /// is decided by who wrote the page since Petard first planted there
    /// ([`Self::page_writer`], #880): Petard alone, proven, its int3 is taken out;
    /// otherwise the bytes stay and the site is left ([`LeftSite`]) for good.
    /// Call [`Self::finish_int3_pass`] once the pass wrote everything. Returns whether
    /// int3 is in place.
    pub(super) fn plant_guarded_int3(
        &mut self,
        via: Pid,
        gate: Option<&Int3Gate>,
        bp_id: u64,
        addr: u64,
    ) -> Result<bool> {
        let pid = self.require_pid().map(Pid::as_raw).ok();
        // A site already left: its verdict stands.
        if pid.is_some_and(|pid| self.guards.left.contains_key(&(pid, bp_id))) {
            return Ok(false);
        }
        let refusal = match (gate, pid) {
            (Some(gate), Some(pid)) => self.int3_refusal(gate, pid, addr),
            _ => None,
        };
        let Some(not_code) = refusal else {
            let own = match (gate, pid) {
                (Some(gate), Some(pid)) if gate.in_own(addr) => Some(pid),
                _ => None,
            };
            let Some(pid) = own else {
                write_proc_mem(via, addr, &[0xCCu8])?;
                return Ok(true);
            };
            // In a guarded page: a site already holding 0xCC is not written again, so
            // Petard's write does not set the page's soft-dirty bit, the evidence of a
            // program write (#880).
            let mut now = [0u8; 1];
            if read_proc_mem(via, addr, &mut now).is_err() || now[0] != 0xCC {
                write_proc_mem(via, addr, &[0xCCu8])?;
            }
            let page = addr & !(PAGE - 1);
            let known = self
                .guards
                .snapshots
                .get(&(pid, page))
                .is_some_and(|s| s.sites.contains(&addr));
            if !known {
                self.guards.snap_pending.push((pid, page, addr));
            }
            return Ok(true);
        };
        let Some(pid) = pid else {
            return Ok(false);
        };
        let original = self
            .active_slot()
            .ok()
            .and_then(|slot| slot.breakpoints.get(&bp_id))
            .and_then(|bp| bp.original);
        let writer = self.page_writer(pid, via, addr);
        let lead = if not_code.contains("writable") {
            "page became writable"
        } else {
            "no longer code"
        };
        let mut now = [0u8; 1];
        let holds_int3 = read_proc_mem(via, addr, &mut now).is_ok() && now[0] == 0xCC;
        let (keep, why) = match (writer, original) {
            (PageWriter::Petard(evidence), Some(original)) => {
                // Petard's own int3, the page otherwise as Petard left it: taken out.
                restore_int3(via, addr, original)?;
                (
                    true,
                    format!(
                        "{lead}; {evidence}, so the int3 was Petard's alone and is taken out (original byte back)"
                    ),
                )
            }
            (PageWriter::ProgramSite(evidence), Some(_)) if holds_int3 => {
                self.guards.left.insert((pid, bp_id), LeftSite::Program);
                (
                    true,
                    format!(
                        "{lead}; {evidence}: its 0xCC is taken for the program's own and left. \
                         A trap there is the program's if it catches SIGTRAP: reported as a \
                         SIGTRAP signal stop and delivered to its handler; if not, it is taken \
                         as this breakpoint and stepped over"
                    ),
                )
            }
            (writer, original) => {
                let evidence = match writer {
                    PageWriter::Petard(e) | PageWriter::ProgramSite(e) | PageWriter::Program(e) => {
                        e
                    }
                };
                if holds_int3 && original.is_some() {
                    self.guards.left.insert((pid, bp_id), LeftSite::StepOver);
                    (
                        true,
                        format!(
                            "{lead}; {evidence}: site left as the program has it. Its 0xCC may \
                             still be Petard's, so Petard keeps the original byte: a hit there \
                             stops as this breakpoint and is stepped over with that byte"
                        ),
                    )
                } else {
                    (
                        false,
                        format!(
                            "{lead}; {evidence}: site left as the program has it (the program \
                             wrote over Petard's int3; Petard dropped its record of the byte)"
                        ),
                    )
                }
            }
        };
        if let Some(bp) = self
            .active_slot_mut()
            .ok()
            .and_then(|slot| slot.breakpoints.get_mut(&bp_id))
        {
            bp.enabled = false;
            if !keep {
                bp.original = None;
            }
        }
        self.guards
            .disabled
            .entry(pid)
            .or_default()
            .push(serde_json::json!({
                "id": bp_id,
                "addr_hex": hex(addr),
                "why": format!(
                    "{why}. Not planted: in memory guarded by no_agent_write, and {not_code}"
                ),
            }));
        Ok(false)
    }

    /// Who wrote the guarded page holding `addr` since Petard first planted a site there
    /// (#880). The page is compared with its copy from then, Petard's int3 sites aside: any
    /// other byte that differs is the program's. With the same bytes the soft-dirty bit
    /// decides:
    /// - Not armed: Petard cleared the bits right after the copy. Clear since, and Petard
    ///   wrote nothing there since (a step-off does), it was Petard's alone; set, the
    ///   program wrote the very bytes already there, the site's 0xCC taken for its own.
    ///   The same while `dirty_pages` is armed: the plant pass folded the bits into its
    ///   record before it cleared them (#878), so Petard's own int3 write, made before
    ///   or after the arm, does not count.
    /// - `dirty_pages` armed (#869) since the copy: its arm cleared the bits. Set (or set
    ///   when a later plant pass folded them) with no Petard write recorded since the arm,
    ///   the program wrote the page.
    ///
    /// Anything else cannot be told, and counts as the program's.
    fn page_writer(&self, pid: i32, via: Pid, addr: u64) -> PageWriter {
        let page = addr & !(PAGE - 1);
        let Some(snap) = self.guards.snapshots.get(&(pid, page)) else {
            return PageWriter::Program("Petard has no copy of the page from when it planted");
        };
        let mut now = vec![0u8; PAGE as usize];
        if read_proc_mem(via, page, &mut now).is_err() {
            return PageWriter::Program("the page cannot be read to compare");
        }
        let sites: Vec<usize> = self
            .active_slot()
            .map(|slot| {
                slot.breakpoints
                    .values()
                    .filter(|bp| bp.original.is_some() && bp.addr & !(PAGE - 1) == page)
                    .map(|bp| (bp.addr - page) as usize)
                    .collect()
            })
            .unwrap_or_default();
        let same = (0..PAGE as usize).all(|i| sites.contains(&i) || now[i] == snap.bytes[i]);
        if !same {
            return PageWriter::Program("the program wrote the page since Petard planted");
        }
        let soft_dirty = || {
            let mut dirty = Vec::new();
            let method = memory::dirty::support().best();
            memory::dirty::dirty_ranges(pid, page, page + PAGE, method, &mut dirty)
                .ok()
                .map(|()| !dirty.is_empty())
        };
        let armed = memory::dirty::petard_wrote_page(pid, page);
        if let Some(wrote) = armed.filter(|_| !snap.soft_dirty_clean) {
            // A later plant pass may have folded and cleared the bits since the arm (#878):
            // the bit is read as the kernel's and the fold's together.
            let dirty = soft_dirty().map(|d| d || memory::dirty::folded_dirty(pid, page));
            return match (dirty, wrote) {
                (Some(true), false) => PageWriter::ProgramSite(
                    "the program wrote its page since the dirty_pages arm (soft-dirty, no Petard \
                     write recorded), with the bytes already there",
                ),
                _ => PageWriter::Program(
                    "who wrote its page cannot be told while dirty_pages is armed (its record \
                     owns the soft-dirty bits, and Petard wrote the page or the bits predate \
                     the copy)",
                ),
            };
        }
        if !snap.soft_dirty_clean {
            return PageWriter::Program(
                "who wrote its page cannot be told (its soft-dirty bits were not cleared when \
                 Petard planted, or were cleared since)",
            );
        }
        if petard_touched(pid, page) {
            return PageWriter::Program(
                "who wrote its page cannot be told (Petard wrote it since it planted, as a \
                 step-off over a hit does, which sets its soft-dirty bit)",
            );
        }
        match soft_dirty() {
            Some(false) => {
                PageWriter::Petard("no write to its page since Petard planted (soft-dirty clear)")
            }
            Some(true) => PageWriter::ProgramSite(
                "the program wrote its page since Petard planted (soft-dirty), with the bytes \
                 already there",
            ),
            None => PageWriter::Program(
                "who wrote its page cannot be told (its soft-dirty bit cannot be read)",
            ),
        }
    }

    /// End of a pass that planted int3 ([`Self::plant_guarded_int3`]): copy each guarded
    /// page a site was first planted into, then clear the soft-dirty bits, so a later pass
    /// can tell who wrote those pages (#880). Only for first plants: a re-plant (each
    /// resume, each step-off) costs no clear. While `dirty_pages` is armed for the address
    /// space, its record owns the bits: what they say since the arm is folded into it
    /// first ([`Self::fold_dirty_bits`], #878), and without that nothing is cleared.
    pub(super) fn finish_int3_pass(&mut self) {
        if self.guards.snap_pending.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.guards.snap_pending);
        pending.sort_unstable();
        pending.dedup();
        let Ok(via) = self.active_slot().map(|slot| slot.mem_task()) else {
            return;
        };
        let mut pages: Vec<(i32, u64)> =
            pending.iter().map(|&(pid, page, _)| (pid, page)).collect();
        pages.dedup();
        for &(pid, page) in &pages {
            let mut bytes = vec![0u8; PAGE as usize];
            if read_proc_mem(via, page, &mut bytes).is_ok() {
                let mut sites: Vec<u64> = self
                    .guards
                    .snapshots
                    .get(&(pid, page))
                    .map(|s| s.sites.clone())
                    .unwrap_or_default();
                sites.extend(
                    pending
                        .iter()
                        .filter(|&&(p, pg, _)| p == pid && pg == page)
                        .map(|&(_, _, a)| a),
                );
                self.guards.snapshots.insert(
                    (pid, page),
                    PageSnap {
                        bytes,
                        sites,
                        soft_dirty_clean: false,
                    },
                );
            } else {
                self.guards.snapshots.remove(&(pid, page));
            }
        }
        let mut pids: Vec<i32> = pages.iter().map(|&(pid, _)| pid).collect();
        pids.dedup();
        for pid in pids {
            // A clear wipes the bits of the whole address space: every copy of it, also
            // another target's sharing it, loses its soft-dirty evidence.
            for ((p, _), snap) in self.guards.snapshots.iter_mut() {
                if *p == pid || same_mm(*p, pid).unwrap_or(false) {
                    snap.soft_dirty_clean = false;
                }
            }
            let cleared = memory::dirty::support().soft_dirty.is_ok()
                && match memory::dirty::armed_in_mm(pid) {
                    None => true,
                    Some(tgid) => self.fold_dirty_bits(tgid, pid),
                }
                && memory::dirty::clear_refs(pid).is_ok();
            if cleared {
                #[cfg(test)]
                INT3_CLEARS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                for &(p, page) in pages.iter().filter(|&&(p, _)| p == pid) {
                    if let Some(snap) = self.guards.snapshots.get_mut(&(p, page)) {
                        snap.soft_dirty_clean = true;
                    }
                }
                // Petard's writes before the clear no longer show; another address
                // space's still do.
                touched_list().retain(|&(tid, _)| !writes_into(tid, pid));
                WATCH_TOUCHES.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }

    /// The soft-dirty bits of `pid`'s address space were cleared outside a plant pass (a
    /// `dirty_pages` arm): no copy of a guarded page there can tell a write by them.
    pub(super) fn soft_dirty_cleared(&mut self, pid: i32) {
        for ((p, _), snap) in self.guards.snapshots.iter_mut() {
            if *p == pid || same_mm(*p, pid).unwrap_or(false) {
                snap.soft_dirty_clean = false;
            }
        }
    }

    /// Breakpoint `id` of `pid` is gone or planted anew: its site is no longer one left
    /// as the program has it. Returns whether it was one.
    pub(super) fn forget_left_site(&mut self, pid: i32, id: u64) -> bool {
        self.guards.left.remove(&(pid, id)).is_some()
    }

    /// Petard put back the original byte at `addr` of `pid` (a breakpoint removed): the
    /// page's copy no longer matches what Petard left, so the next plant there takes a
    /// new one (#880).
    pub(super) fn forget_page_copy(&mut self, pid: i32, addr: u64) {
        self.guards.snapshots.remove(&(pid, addr & !(PAGE - 1)));
    }

    /// A trap at `addr` of `pid` where a disabled breakpoint's site was left as the
    /// program has it (#880): the breakpoint and what the trap is. Noted for the stop's
    /// `breakpoint_disabled`.
    pub(super) fn left_site_hit(
        &mut self,
        pid: i32,
        tid: i32,
        addr: u64,
    ) -> Option<(u64, LeftSite)> {
        let slot = self.targets.get(&pid)?;
        let (id, mut kind) = slot
            .breakpoints
            .values()
            .filter(|bp| bp.addr == addr && bp.original.is_some())
            .filter_map(|bp| Some((bp.id, *self.guards.left.get(&(pid, bp.id))?)))
            .min()?;
        // The same bytes rewritten may also be a copy of the page with Petard's int3 in
        // it (code that copies a function onto itself): a SIGTRAP the program does not
        // catch would kill a program that runs fine natively. Only a program that
        // catches SIGTRAP gets it; otherwise the trap is stepped over (#880).
        let caught = kind == LeftSite::Program && catches_sigtrap(tid);
        let why = match kind {
            LeftSite::StepOver => {
                "hit at a disabled site: the int3 left there may be Petard's, so the trap is \
                 taken as this breakpoint and stepped over with the original byte; the site \
                 keeps its 0xCC"
            }
            LeftSite::Program if caught => {
                "trap at a disabled site whose 0xCC the program wrote itself, and the program \
                 catches SIGTRAP: the program's own int3, so its SIGTRAP is delivered to it \
                 (not a hit of this breakpoint); the site keeps its 0xCC"
            }
            LeftSite::Program => {
                kind = LeftSite::StepOver;
                "hit at a disabled site whose 0xCC may be the program's own (it rewrote the \
                 page with the bytes there), but no SIGTRAP handler is installed: the trap \
                 is taken as this breakpoint and stepped over with the original byte, so a \
                 copy of Petard's int3 does not kill the program; the site keeps its 0xCC"
            }
        };
        self.guards
            .disabled
            .entry(pid)
            .or_default()
            .push(serde_json::json!({ "id": id, "addr_hex": hex(addr), "why": why }));
        Some((id, kind))
    }

    /// When guard `id` (just applied) is a `no_agent_write` range holding Petard int3s
    /// planted in data before it existed (#850): those sites and a warning. The guard does
    /// not lift them; the program reads 0xCC there until they are removed.
    pub fn guard_int3_warning(&mut self, id: &str) -> Option<Value> {
        // Only a `no_agent_write` guard can warn: looked up by id first, so applying
        // many value guards does not list every guard per apply (quadratic, #850).
        let rule = self.ir.nodes.get(id)?.props.get("memory")?.get("rule")?;
        if rule != "no_agent_write" {
            return None;
        }
        // This guard's row only: listing every guard per apply made applying many
        // `no_agent_write` guards quadratic (#878).
        let g = self
            .ir
            .active_memory_guard(id)
            .filter(|g| g["rule"] == "no_agent_write")?;
        let pid = pid_of(&g)?;
        let (addr, len) = range_of(&g);
        let end = addr.saturating_add(len);
        let mut sites: Vec<(u64, u64)> = self
            .targets
            .get(&pid)?
            .breakpoints
            .values()
            .filter(|bp| !is_internal_bp(bp.id))
            .filter(|bp| bp.original.is_some() && bp.addr >= addr && bp.addr < end)
            .map(|bp| (bp.id, bp.addr))
            .collect();
        sites.sort_unstable();
        sites.retain(|&(_, at)| self.int3_in_code(pid, at).is_err());
        if sites.is_empty() {
            return None;
        }
        Some(serde_json::json!({
            "petard_int3_in_data": sites
                .into_iter()
                .map(|(id, at)| serde_json::json!({ "breakpoint": id, "addr_hex": hex(at) }))
                .collect::<Vec<_>>(),
            "warning": "Petard software breakpoints planted before this guard write 0xCC into \
                        the guarded data, which the program reads; the guard does not lift \
                        them. Remove them (remove_breakpoint), or use kind: hardware",
        }))
    }

    fn guarded_error(
        &self,
        hits: Vec<(Value, String)>,
        addr: u64,
        len: usize,
        tool: &str,
        why: Option<&str>,
    ) -> Result<()> {
        let Some((g, via)) = hits.first() else {
            return Ok(());
        };
        let (gaddr, glen) = range_of(g);
        let key = g["key"].as_str().unwrap_or_default();
        let id = g["id"].as_str().unwrap_or_default();
        let author = g["author"].as_str().unwrap_or_default();
        let end = addr.saturating_add(len as u64);
        let how = reach(via);
        let mut data = serde_json::json!({
            "error": "guarded",
            "tool": tool,
            "guard_id": id,
            "key": key,
            "rule": "no_agent_write",
            "author": author,
            "target_id": g["target_id"],
            "range": {
                "addr_hex": hex(gaddr),
                "end_hex": hex(gaddr.saturating_add(glen)),
                "len": glen,
            },
            "write": { "addr_hex": hex(addr), "end_hex": hex(end), "len": len },
            "via": via,
            "guards": hits.len(),
        });
        if let Some(why) = self.guards.stale_why(g) {
            data["stale"] = why.into();
        }
        if let Some(why) = why {
            data["why"] = why.into();
        }
        Err(GuardedWrite {
            message: format!(
                "guarded: {tool} of [{}, {}) reaches memory guard `{key}` ({id}, \
                 no_agent_write, set by {author}) on [{}, {}) of {}{how}{}; refused, nothing \
                 was written. Write outside the range; only a person can retire a guard",
                hex(addr),
                hex(end),
                hex(gaddr),
                hex(gaddr.saturating_add(glen)),
                g["target_id"].as_str().unwrap_or_default(),
                why.map(|w| format!(" ({w})")).unwrap_or_default(),
            ),
            data,
        }
        .into())
    }

    /// A guard was applied (again) over MCP or HTTP: it binds as named now (#845). The
    /// answer carries [`Self::guard_int3_warning`] when it covers Petard int3s in data.
    pub fn guard_applied(&mut self, id: &str) -> Option<Value> {
        self.guards.applied(id);
        self.guard_int3_warning(id)
    }

    /// Mark `pid`'s active guards stale (`exec` or `exited`), each once, and queue them
    /// for the next stop's `guards_stale`.
    pub(super) fn guards_stale(&mut self, pid: i32, why: &'static str) {
        let target_id = memory::target_id(pid);
        for g in self.ir.active_memory_guards(Some(&target_id)) {
            let id = g["id"].as_str().unwrap_or_default().to_string();
            match self.guards.stale_why(&g) {
                Some("exited") => continue,
                Some(old) if old == why => continue,
                _ => {}
            }
            self.guards.stale.insert(
                id.clone(),
                Stale {
                    why,
                    target_id: target_id.clone(),
                },
            );
            let (addr, len) = range_of(&g);
            let effect = match (why, g["rule"].as_str()) {
                ("exec", Some("no_agent_write")) => {
                    "the guard names the old image's memory; it still refuses agent writes \
                     there until a person retires it or it is applied again"
                }
                ("exec", _) => {
                    "the guard names the old image's memory; its value check has stopped until \
                     it is applied again"
                }
                _ => "the target is gone; the guard no longer binds anything under this pid",
            };
            self.guards
                .notices
                .entry(pid)
                .or_default()
                .push(serde_json::json!({
                    "guard_id": id,
                    "key": g["key"],
                    "rule": g["rule"],
                    "addr_hex": hex(addr),
                    "len": len,
                    "reason": why,
                    "effect": effect,
                }));
        }
    }

    /// A target leaves the session (`forget_pid`): if its process is gone, its guards
    /// are stale for good. A detached target that still runs keeps them.
    pub(super) fn guards_forget(&mut self, pid: i32) {
        if !process_alive(Pid::from_raw(pid)) {
            self.guards_stale(pid, "exited");
        }
    }

    /// At a stop handed back to the agent: check `pid`'s value guards against its memory
    /// and registers now (`guard_violations`, `guard_errors`), and list the guards that
    /// went stale since its previous stop (`guards_stale`).
    pub(super) fn guards_at_stop(&mut self, reason: &mut StopReason, pid: i32, gone: bool) {
        if gone {
            self.guards_stale(pid, "exited");
        }
        if let Some(stale) = self.guards.notices.remove(&pid) {
            reason.guards_stale = Some(stale);
        }
        if let Some(disabled) = self.guards.disabled.remove(&pid) {
            reason.breakpoint_disabled = Some(disabled);
        }
        if gone || !self.targets.contains_key(&pid) {
            return;
        }
        let checks: Vec<Value> = self
            .ir
            .active_memory_guards(Some(&memory::target_id(pid)))
            .into_iter()
            .filter(|g| g["rule"] != "no_agent_write")
            .filter(|g| self.guards.stale_why(g).is_none())
            .collect();
        if checks.is_empty() {
            return;
        }
        let (checks, skipped) = checks_in_order(checks);
        if !skipped.is_empty() {
            reason.guard_checks_skipped = Some(skipped.len());
            reason.guard_checks_skipped_keys =
                Some(skipped.into_iter().take(MAX_SKIPPED_KEYS).collect());
        }
        let Some(via) = self.targets.get(&pid).map(TargetSlot::mem_task) else {
            return;
        };
        let tid = reason
            .tid
            .map(Pid::from_raw)
            .or_else(|| self.current_tid().ok())
            .unwrap_or(Pid::from_raw(pid));
        let Ok(regs) = get_user_regs(tid) else {
            return;
        };
        // Compile every expression first (one maps read for all of their symbols), then
        // evaluate against this stop.
        let compiled: Vec<(Value, Result<Vec<crate::eval::CompiledExpr>>)> = {
            let mut lookup = self.symbol_lookup();
            checks
                .into_iter()
                .map(|g| {
                    let expr = g["expr"].as_str().unwrap_or_default().to_string();
                    let parts = if g["rule"] == "value_in" {
                        split_values(&expr)
                    } else {
                        vec![expr.as_str()]
                    };
                    let out = if parts.len() > MAX_VALUES {
                        Err(anyhow!("value_in takes at most {MAX_VALUES} values"))
                    } else {
                        parts
                            .iter()
                            .map(|p| crate::eval::compile(p, &regs, &mut lookup))
                            .collect()
                    };
                    (g, out)
                })
                .collect()
        };
        let read = |addr: u64, len: usize| -> Result<Vec<u8>> {
            let mut buf = vec![0u8; len];
            read_proc_mem(via, addr, &mut buf)?;
            Ok(buf)
        };
        let mut violations = Vec::new();
        let mut errors = Vec::new();
        for (g, exprs) in compiled {
            let id = g["id"].as_str().unwrap_or_default().to_string();
            match self.check_guard(&g, exprs, &regs, read) {
                Ok(None) => {
                    self.guards.errored.remove(&id);
                }
                Ok(Some(row)) => violations.push((g, row)),
                Err(e) => {
                    // Reported once until it evaluates again.
                    if self.guards.errored.insert(id.clone()) {
                        errors.push(serde_json::json!({
                            "guard_id": id,
                            "key": g["key"],
                            "rule": g["rule"],
                            "expr": g["expr"],
                            "error": format!("{e:#}"),
                        }));
                    }
                }
            }
        }
        if !errors.is_empty() {
            reason.guard_errors = Some(errors);
        }
        if violations.is_empty() {
            return;
        }
        let process = self.ir.process_node_id();
        let mut rows = Vec::new();
        for (g, row) in violations {
            if let Some(process) = &process {
                let mut props = BTreeMap::new();
                for k in [
                    "rule",
                    "expr",
                    "observed_hex",
                    "observed",
                    "expected",
                    "value",
                ] {
                    if !row[k].is_null() {
                        props.insert(k.to_string(), row[k].clone());
                    }
                }
                props.insert("pc".into(), serde_json::json!(reason.pc_hex));
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                props.insert("at_unix_ms".into(), serde_json::json!(now));
                self.ir.upsert_edge(
                    crate::ir::EdgeKind::Violates,
                    g["id"].as_str().unwrap_or_default(),
                    process,
                    props,
                    crate::ir::Provenance::system("guard_check"),
                );
            }
            rows.push(row);
        }
        reason.guard_violations = Some(rows);
    }

    /// One value guard at this stop: `Ok(Some(row))` when it fails, `Ok(None)` when it
    /// holds, `Err` when it cannot be evaluated (unreadable range, bad expression).
    fn check_guard(
        &self,
        g: &Value,
        exprs: Result<Vec<crate::eval::CompiledExpr>>,
        regs: &Value,
        mut read: impl FnMut(u64, usize) -> Result<Vec<u8>> + Copy,
    ) -> Result<Option<Value>> {
        let exprs = exprs?;
        let rule = g["rule"].as_str().unwrap_or_default();
        let (addr, len) = range_of(g);
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        let shown = len.min(OBSERVED_BYTES);
        let bytes = read(addr, shown).context("read the guarded range")?;
        let mut row = serde_json::json!({
            "guard_id": g["id"],
            "key": g["key"],
            "rule": rule,
            "expr": g["expr"],
            "author": g["author"],
            "addr_hex": hex(addr),
            "len": len,
            "observed_hex": hex::encode(&bytes),
        });
        if len > OBSERVED_BYTES {
            row["observed_truncated"] = true.into();
        }
        let value_of = |e: &crate::eval::CompiledExpr| -> Result<u64> {
            e.eval(regs, read)?["value"]
                .as_u64()
                .ok_or_else(|| anyhow!("`{}` has no integer value", e.text()))
        };
        let failed = match rule {
            "invariant" => {
                let v = value_of(&exprs[0])?;
                row["value"] = v.into();
                v == 0
            }
            "value_eq" | "value_in" => {
                if len > 8 {
                    bail!(
                        "{rule} reads the range as an integer of at most 8 bytes; this guard \
                         covers {len} (use invariant with loads instead)"
                    );
                }
                let observed = le_value(&bytes);
                row["observed"] = observed.into();
                let wanted = exprs
                    .iter()
                    .map(|e| value_of(e).map(|v| truncate(v, len)))
                    .collect::<Result<Vec<u64>>>()?;
                let holds = wanted.contains(&observed);
                row["expected"] = if rule == "value_eq" {
                    wanted[0].into()
                } else {
                    wanted.into()
                };
                !holds
            }
            other => bail!("unknown guard rule {other}"),
        };
        Ok(failed.then_some(row))
    }

    /// For `list_memory_guards`: each row of an active target gets `stale` (why) when it
    /// went stale, and `petard_int3_sites`, the software breakpoints Petard keeps planted
    /// inside the range (allowed in code only, and listed here).
    pub fn annotate_memory_guards(&self, guards: &mut [Value]) {
        for g in guards.iter_mut() {
            if let Some(why) = self.guards.stale_why(g) {
                g["stale"] = why.into();
            }
            let Some(slot) = pid_of(g).and_then(|p| self.targets.get(&p)) else {
                continue;
            };
            let (addr, len) = range_of(g);
            let end = addr.saturating_add(len);
            let mut sites: Vec<(u64, u64)> = slot
                .breakpoints
                .values()
                .filter(|bp| bp.original.is_some() && bp.addr >= addr && bp.addr < end)
                .map(|bp| (bp.id, bp.addr))
                .collect();
            sites.sort_unstable();
            if !sites.is_empty() {
                g["petard_int3_sites"] = sites
                    .into_iter()
                    .map(|(id, at)| serde_json::json!({ "breakpoint": id, "addr_hex": hex(at) }))
                    .collect::<Vec<_>>()
                    .into();
            }
        }
    }
}

/// Carry the once-only guard notices of a stop an operation discards (`run_to`'s step
/// off the current pc, #845) into the stop it reports: `guards_stale` and `guard_errors`.
pub(super) fn carry_guard_notices(from: &Value, into: &mut Value) {
    for key in ["guards_stale", "guard_errors"] {
        let Some(earlier) = from[key].as_array().filter(|a| !a.is_empty()) else {
            continue;
        };
        let mut rows = earlier.clone();
        if let Some(later) = into[key].as_array() {
            rows.extend(later.iter().cloned());
        }
        if let Some(obj) = into.as_object_mut() {
            obj.insert(key.into(), rows.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #880: Petard's writes are noted per address space: a page written in one target
    /// says nothing of the same address in another.
    #[test]
    fn petard_writes_are_noted_per_address_space() {
        let mut a = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut b = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (pa, pb) = (a.id() as i32, b.id() as i32);
        let page = 0x7000_1234_5000u64;
        WATCH_TOUCHES.store(true, std::sync::atomic::Ordering::Release);
        note_petard_write(pa, page + 8, 1);
        assert!(petard_touched(pa, page));
        assert!(!petard_touched(pb, page), "another process's page");
        assert!(!petard_touched(pa, page + PAGE), "another page");
        // A clear for one address space keeps the other's.
        note_petard_write(pb, page, 1);
        touched_list().retain(|&(tid, _)| !writes_into(tid, pa));
        assert!(!petard_touched(pa, page));
        assert!(petard_touched(pb, page));
        touched_list().retain(|&(tid, _)| tid != pb);
        let _ = (a.kill(), b.kill(), a.wait(), b.wait());
    }

    #[test]
    fn value_in_splits_at_top_level_commas_only() {
        assert_eq!(split_values("1, 2,3"), vec!["1", "2", "3"]);
        assert_eq!(
            split_values("caller(\"f,g\", 2), *(u32)(rsp+8)"),
            vec!["caller(\"f,g\", 2)", "*(u32)(rsp+8)"]
        );
        assert_eq!(split_values("7"), vec!["7"]);
    }

    #[test]
    fn range_values_are_little_endian_and_cut_to_width() {
        assert_eq!(le_value(&[0x2a, 0, 0, 0]), 42);
        assert_eq!(le_value(&[0x01, 0x02]), 0x0201);
        assert_eq!(truncate(0x1_0000_0005, 4), 5);
        assert_eq!(truncate(u64::MAX, 8), u64::MAX);
        assert_eq!(truncate(0x1ff, 1), 0xff);
    }

    /// #845: 32 agent guards keyed before a person's (`a00`..`a31` < `q-bound`) used to
    /// fill the cap; a person's guards come first and have their own cap.
    #[test]
    fn a_persons_guards_are_checked_before_the_agents() {
        let row = |key: &str, author: &str| serde_json::json!({ "key": key, "author": author });
        let mut checks: Vec<Value> = (0..40).map(|i| row(&format!("a{i:02}"), "agent")).collect();
        checks.push(row("q-bound", "human"));
        let (order, skipped) = checks_in_order(checks);
        assert_eq!(order[0]["key"], "q-bound");
        assert_eq!(order.len(), 1 + MAX_CHECKS);
        assert_eq!(skipped.len(), 40 - MAX_CHECKS);
        assert_eq!(skipped[0], format!("a{MAX_CHECKS:02}"));
        // A person's are never skipped (#850), and the agent's left out are named.
        let mut many: Vec<Value> = (0..100)
            .map(|i| row(&format!("h{i:03}"), "human"))
            .collect();
        many.extend((0..40).map(|i| row(&format!("a{i:02}"), "agent")));
        let (order, skipped) = checks_in_order(many);
        assert_eq!(order.len(), 100 + MAX_CHECKS);
        assert!(order[..100].iter().all(|g| g["author"] == "human"));
        assert_eq!(
            skipped,
            (MAX_CHECKS..40)
                .map(|i| format!("a{i:02}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_reach_that_cannot_be_told_reads_once_without_by() {
        assert_eq!(reach("address"), " by address");
        let told = reach(
            "cannot tell whether pid 1 shares the address space of guarded pid 2 (kcmp: EPERM)",
        );
        assert_eq!(
            told,
            ": cannot tell whether pid 1 shares the address space of guarded pid 2 (kcmp: EPERM)"
        );
        assert!(!told.contains("refused"), "{told}");
    }

    #[test]
    fn staleness_belongs_to_the_target_it_was_for() {
        let mut store = GuardStore::default();
        store.stale.insert(
            "c1".into(),
            Stale {
                why: "exited",
                target_id: "pid:7".into(),
            },
        );
        let at = |t: &str| serde_json::json!({ "id": "c1", "target_id": t });
        assert_eq!(store.stale_why(&at("pid:7")), Some("exited"));
        // The person applied the key again for the new process: it binds.
        assert_eq!(store.stale_why(&at("pid:9")), None);
        store.applied("c1");
        assert_eq!(store.stale_why(&at("pid:7")), None);
    }

    #[test]
    fn file_spans_name_the_file_pages_a_range_covers() {
        let maps = memory::parse_maps_text(
            "7f0000000000-7f0000002000 rw-s 00001000 00:01 4242 /memfd:g (deleted)\n\
             7f0000010000-7f0000011000 rw-p 00000000 00:00 0 \n\
             7f0000020000-7f0000022000 rw-p 00000000 00:01 4242 /memfd:g (deleted)\n",
        );
        let s = file_spans(&maps, 0x7f0000001ff0, 0x20, false);
        assert_eq!(s, vec![("00:01".to_string(), 4242, 0x2ff0, 0x10)]);
        assert!(file_spans(&maps, 0x7f0000010000, 8, false).is_empty());
        // A private mapping is no alias for a writer.
        assert!(file_spans(&maps, 0x7f0000020000, 8, true).is_empty());
        assert_eq!(file_spans(&maps, 0x7f0000020000, 8, false).len(), 1);
    }

    #[test]
    fn noted_stops_carry_their_once_only_notices() {
        let first = serde_json::json!({ "guards_stale": [{"guard_id": "c1"}] });
        let mut last = serde_json::json!({ "kind": "run_to" });
        carry_guard_notices(&first, &mut last);
        assert_eq!(last["guards_stale"][0]["guard_id"], "c1");
        let mut both = serde_json::json!({ "guard_errors": [{"guard_id": "c2"}] });
        carry_guard_notices(
            &serde_json::json!({ "guard_errors": [{"guard_id": "c1"}] }),
            &mut both,
        );
        assert_eq!(both["guard_errors"].as_array().unwrap().len(), 2);
    }
}
