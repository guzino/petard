// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `thread_census` (#456): what every thread of a stopped target waits on, who holds
//! it, and the wait-for cycles among them, in one call.
//!
//! Built on `list_threads`' per-thread facts (#454: the blocked syscall, futex address
//! and value). A futex wait is named by the glibc entry points among the waiting
//! thread's innermost frames (`pthread_mutex_lock`, `pthread_cond_wait`,
//! `pthread_join`, ...), and checked against the memory it waits on: a mutex's owner is
//! `__data.__owner` (offset from the program's DWARF when it has `pthread_mutex_t`,
//! else glibc x86_64's +8), a PI mutex's the futex word's TID bits, and a join's target
//! the thread whose TCB holds the futex word (glibc waits on `struct pthread.tid`).
//! Edges go from a waiter to the owner; cycles are the strongly connected components
//! with more than one thread, or a thread waiting on itself.
//!
//! Many threads usually wait in the same code on the same few objects, so the frame
//! rules, frame locations and address classes are cached per address for one call, and
//! the threads' registers are read once (#830: 261 threads took 4 s).

use super::*;
use crate::symbols::FrameRule;
use std::cell::RefCell;
use std::collections::BTreeSet;

/// Frames unwound per thread to find the user code it waits in (`at`).
const MAX_FRAMES: usize = 16;
/// `FUTEX_TID_MASK`: the owner's tid in a PI futex word.
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
/// glibc's `__kind` bits: the type (normal, recursive, errorcheck, adaptive) in the low
/// two, then robust (16), priority inheritance (32), priority protection (64), process
/// shared (128) and the elision flags (256, 512).
const MUTEX_KIND_BITS: u32 = 0x3 | 0x10 | 0x20 | 0x40 | 0x80 | 0x100 | 0x200;
const MUTEX_KIND_ROBUST: u32 = 0x10;
const MUTEX_KIND_PI: u32 = 0x20;
const MUTEX_KIND_PSHARED: u32 = 0x80;

/// `pthread_mutex_t.__data`'s `__lock`, `__owner`, `__nusers` and `__kind` offsets:
/// from the program's DWARF when it describes the type, else glibc x86_64's 0, 8, 12
/// and 16.
struct MutexLayout {
    lock: u64,
    owner: u64,
    nusers: u64,
    kind: u64,
    from_dwarf: bool,
}

impl MutexLayout {
    fn of(resolver: &Resolver) -> MutexLayout {
        let members = resolver
            .main_module_path()
            .ok()
            .and_then(|path| {
                crate::symbols::type_layout_live(&path, "pthread_mutex_t", 1, None).ok()
            })
            .map(|(_, _, members)| members)
            .unwrap_or_default();
        let at = |name: &str| {
            members
                .iter()
                .find(|m| m.name == name)
                .and_then(|m| m.offset)
        };
        match (
            at("__data.__lock"),
            at("__data.__owner"),
            at("__data.__nusers"),
            at("__data.__kind"),
        ) {
            (Some(lock), Some(owner), Some(nusers), Some(kind)) => MutexLayout {
                lock,
                owner,
                nusers,
                kind,
                from_dwarf: true,
            },
            _ => MutexLayout {
                lock: 0,
                owner: 8,
                nusers: 12,
                kind: 16,
                from_dwarf: false,
            },
        }
    }
}

/// Whether the futex word at `uaddr` reads as the `__lock` of a locked non-PI glibc
/// mutex: a `__kind` of known bits without priority inheritance (a PI mutex waits in
/// `FUTEX_LOCK_PI`), at least one user (`__nusers`, which a locked mutex counts), and a
/// lock word a locked mutex of that kind holds: 1 (locked) or 2 (locked, waiters) for a
/// plain one, the owner's tid (with the waiters bit) for a robust one (#830). A small
/// `__kind` (0, 1) alone is common in any array of ints. The `__kind` read, when it is.
fn locked_mutex_kind(
    read_u32: &dyn Fn(u64) -> Option<u32>,
    uaddr: u64,
    layout: &MutexLayout,
    owner: Option<u32>,
) -> Option<u32> {
    let base = uaddr.checked_sub(layout.lock)?;
    let lock = read_u32(base)?;
    let kind = read_u32(base + layout.kind)?;
    let nusers = read_u32(base + layout.nusers)?;
    let lock_ok = if kind & MUTEX_KIND_ROBUST != 0 {
        lock != 0 && Some(lock & FUTEX_TID_MASK) == owner
    } else {
        matches!(lock, 1 | 2)
    };
    (lock_ok && nusers >= 1 && kind & !MUTEX_KIND_BITS == 0 && kind & MUTEX_KIND_PI == 0)
        .then_some(kind)
}

/// What a futex wait is, by glibc's entry points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Primitive {
    Mutex,
    Condvar,
    Rwlock,
    Join,
    Semaphore,
    /// glibc's internal low-level lock (`__lll_lock_wait` with no mutex frame above it).
    LowLevelLock,
}

impl Primitive {
    fn name(self) -> &'static str {
        match self {
            Primitive::Mutex => "mutex",
            Primitive::Condvar => "condvar",
            Primitive::Rwlock => "rwlock",
            Primitive::Join => "pthread_join",
            Primitive::Semaphore => "semaphore",
            Primitive::LowLevelLock => "lll_lock",
        }
    }
}

/// The primitive one frame's symbol names, if any.
fn primitive_of_symbol(symbol: &str) -> Option<Primitive> {
    let s = symbol.trim_start_matches('_').to_ascii_lowercase();
    // An unlock wakes waiters (FUTEX_WAKE, FUTEX_UNLOCK_PI): it waits on nothing.
    if s.contains("unlock") {
        None
    } else if s.contains("pthread_mutex_") && s.contains("lock") {
        Some(Primitive::Mutex)
    } else if s.contains("pthread_cond_") && s.contains("wait") {
        Some(Primitive::Condvar)
    } else if s.contains("pthread_rwlock_") {
        Some(Primitive::Rwlock)
    } else if s.contains("pthread_join")
        || s.contains("clockjoin")
        || s.contains("timedjoin")
        || s.contains("tryjoin")
    {
        Some(Primitive::Join)
    } else if s.contains("sem_") && s.contains("wait") {
        Some(Primitive::Semaphore)
    } else if s.contains("lll_lock_wait") {
        Some(Primitive::LowLevelLock)
    } else {
        None
    }
}

/// A futex op that blocks the caller: `FUTEX_WAIT*` (`WAIT_BITSET`, `WAIT_REQUEUE_PI`)
/// and `FUTEX_LOCK_PI*`. A wake, requeue or unlock waits on nothing.
fn is_futex_wait(op_name: &str) -> bool {
    op_name.starts_with("FUTEX_WAIT") || op_name.starts_with("FUTEX_LOCK_PI")
}

/// The primitive the innermost `frames` frames name. `__lll_lock_wait` is the lock
/// wait of a mutex, and of a condvar re-taking its mutex, when a mutex or condvar
/// frame follows it: the thread waits on a mutex either way.
fn primitive_of_frames(symbols: &[Option<String>], frames: usize) -> Option<Primitive> {
    let mut found = symbols
        .iter()
        .take(frames)
        .filter_map(|s| primitive_of_symbol(s.as_deref()?));
    let first = found.next()?;
    if first != Primitive::LowLevelLock {
        return Some(first);
    }
    match found.next() {
        Some(Primitive::Mutex | Primitive::Condvar) => Some(Primitive::Mutex),
        Some(other) => Some(other),
        None => Some(Primitive::LowLevelLock),
    }
}

/// Wait-for cycles of `edges` (waiter -> owner) by Tarjan's strongly connected
/// components: each component of two or more threads, and each thread that waits on
/// itself, sorted; the cycles in order of their lowest tid.
fn cycles(edges: &BTreeMap<i32, i32>) -> Vec<Vec<i32>> {
    struct Tarjan<'a> {
        edges: &'a BTreeMap<i32, i32>,
        index: BTreeMap<i32, usize>,
        low: BTreeMap<i32, usize>,
        stack: Vec<i32>,
        on_stack: BTreeSet<i32>,
        out: Vec<Vec<i32>>,
    }
    impl Tarjan<'_> {
        fn visit(&mut self, v: i32) {
            let i = self.index.len();
            self.index.insert(v, i);
            self.low.insert(v, i);
            self.stack.push(v);
            self.on_stack.insert(v);
            if let Some(&w) = self.edges.get(&v) {
                if !self.index.contains_key(&w) {
                    self.visit(w);
                    let lw = self.low[&w];
                    let lv = self.low.get_mut(&v).expect("visited");
                    *lv = (*lv).min(lw);
                } else if self.on_stack.contains(&w) {
                    let iw = self.index[&w];
                    let lv = self.low.get_mut(&v).expect("visited");
                    *lv = (*lv).min(iw);
                }
            }
            if self.low[&v] == self.index[&v] {
                let mut scc = Vec::new();
                while let Some(w) = self.stack.pop() {
                    self.on_stack.remove(&w);
                    scc.push(w);
                    if w == v {
                        break;
                    }
                }
                let self_loop = self.edges.get(&v) == Some(&v);
                if scc.len() > 1 || self_loop {
                    scc.sort_unstable();
                    self.out.push(scc);
                }
            }
        }
    }
    let mut t = Tarjan {
        edges,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        out: Vec::new(),
    };
    for &v in edges.keys() {
        if !t.index.contains_key(&v) {
            t.visit(v);
        }
    }
    t.out.sort();
    t.out
}

/// One thread's innermost frames: symbol names and labels, up to `MAX_FRAMES`.
struct Stack {
    symbols: Vec<Option<String>>,
    labels: Vec<String>,
    /// The first frame outside libc and the dynamic loader: where the program waits.
    at: Option<String>,
}

fn libc_module(module: &str) -> bool {
    let base = module.rsplit('/').next().unwrap_or(module);
    base.starts_with("libc.so")
        || base.starts_with("libc-")
        || base.starts_with("libpthread")
        || base.starts_with("ld-linux")
}

impl DebugSession {
    /// `thread_census {tids?, frames?}`.
    pub fn thread_census(&mut self, tids: Option<&[i32]>, frames: usize) -> Result<Value> {
        let frames = frames.clamp(1, MAX_FRAMES);
        let listed = self.list_threads_with(false, true)?;
        let rows = listed["threads"].as_array().cloned().unwrap_or_default();
        let all: BTreeSet<i32> = rows
            .iter()
            .filter_map(|r| r["tid"].as_i64().map(|t| t as i32))
            .collect();
        if let Some(want) = tids {
            if let Some(bad) = want.iter().find(|t| !all.contains(t)) {
                bail!(
                    "thread {bad} is not a thread of the target; threads: {all:?} (list_threads)"
                );
            }
        }
        let via = self.mem_pid()?;
        let (regions, resolver) = self
            .regions_and_resolver()
            .map_err(|e| self.escalate_gone(e))?;
        let shadow = self.breakpoint_shadow();
        let layout = MutexLayout::of(&resolver);
        let owner_offset = layout.owner;
        let owner_offset_from = if layout.from_dwarf {
            "dwarf"
        } else {
            "glibc_x86_64"
        };
        let read_u32 = |addr: u64| {
            let mut b = [0u8; 4];
            read_proc_mem(via, addr, &mut b)
                .ok()
                .map(|()| u32::from_ne_bytes(b))
        };
        // Read once for every futex word classified, not once per word (#830).
        let threads = self.classify_threads(&resolver).ok();
        let mut classes: HashMap<u64, Option<memory::classify::AddrClass>> = HashMap::new();
        let mut walk = Walk {
            resolver: &resolver,
            rules: RefCell::new(HashMap::new()),
            locations: HashMap::new(),
            trampolines: HashMap::new(),
        };
        let mut entries: Vec<Value> = Vec::new();
        let mut edges = BTreeMap::new();
        let mut running = BTreeSet::new();
        for row in &rows {
            let Some(tid) = row["tid"].as_i64().map(|t| t as i32) else {
                continue;
            };
            let stack = census_stack(tid, &mut walk, &shadow, frames);
            let sc = &row["syscall"];
            let mut e = serde_json::json!({
                "tid": tid,
                "state": row["state"],
                "blocked_in": Value::Null,
                "on": Value::Null,
                "owner_tid": Value::Null,
                "at": stack.at.clone().or_else(|| row["pc_location"].as_str().map(str::to_string)),
                "frames": stack.labels.iter().take(frames).collect::<Vec<_>>(),
            });
            let in_call = sc.is_object() && sc["at_entry"] != true;
            if !in_call {
                // Stopped in user space (or about to make a call): it was running.
                e["running"] = serde_json::json!(true);
                if sc["at_entry"] == true {
                    e["about_to_call"] = sc["name"].clone();
                }
                running.insert(tid);
                entries.push(e);
                continue;
            }
            let name = sc["name"].as_str().unwrap_or("syscall");
            e["blocked_in"] = serde_json::json!(name);
            if let Some(uaddr) = sc["futex"]["uaddr"].as_u64() {
                let op = sc["futex"]["op_name"].as_str().unwrap_or_default();
                // Only a wait names a primitive and an owner: a thread in FUTEX_WAKE (an
                // unlock) is not a waiter.
                let waits = is_futex_wait(op);
                let class = classes
                    .entry(uaddr)
                    .or_insert_with(|| {
                        let t = threads.as_ref()?;
                        Some(t.classify(uaddr, &regions, &resolver))
                    })
                    .clone();
                let object = match &class {
                    Some(c) if c.class == "module" => {
                        resolver.label(uaddr).unwrap_or_else(|| c.summary.clone())
                    }
                    Some(c) => c.summary.clone(),
                    None => format!("0x{uaddr:x}"),
                };
                let tcb_of = class.as_ref().and_then(|c| c.tcb_of);
                let named = primitive_of_frames(&stack.symbols, frames);
                // glibc joins by waiting on the joined thread's `struct pthread.tid`.
                let joined = tcb_of
                    .filter(|t| all.contains(t) && sc["futex"]["val"].as_u64() == Some(*t as u64));
                let pi = op.starts_with("FUTEX_LOCK_PI");
                // A shared futex (no FUTEX_PRIVATE_FLAG): other processes may wait and own.
                let shared_futex = !op.contains("PRIVATE");
                let owner_word = if pi {
                    read_u32(uaddr).map(|w| w & FUTEX_TID_MASK)
                } else {
                    uaddr
                        .checked_sub(layout.lock)
                        .and_then(|base| read_u32(base + owner_offset))
                };
                let mutex_kind = (!pi)
                    .then(|| locked_mutex_kind(&read_u32, uaddr, &layout, owner_word))
                    .flatten();
                let owner = owner_word.map(|w| w as i32).filter(|w| *w > 0);
                // Without a glibc frame naming it, a word whose owner field names a target
                // thread is a mutex only when the memory is one: the lock word set and a
                // valid `__kind` at the offsets the program's DWARF gives (#830). Else
                // that thread is only an `owner_guess`, never an edge.
                let from_memory = waits
                    && named.is_none()
                    && joined.is_none()
                    && !pi
                    && owner.is_some_and(|o| all.contains(&o));
                let confirmed = from_memory && layout.from_dwarf && mutex_kind.is_some();
                let kind = match named {
                    _ if !waits => None,
                    Some(k) => Some(k),
                    None if joined.is_some() => Some(Primitive::Join),
                    None if pi || confirmed => Some(Primitive::Mutex),
                    None => None,
                };
                if from_memory && !confirmed {
                    e["owner_guess"] = serde_json::json!(owner);
                    e["note"] = serde_json::json!(format!(
                        "the word at +{owner_offset} names thread {}, as a mutex's owner field \
                         would, but no glibc frame names a mutex and the memory is not \
                         confirmed as a locked pthread_mutex_t ({}): no owner or edge",
                        owner.unwrap_or_default(),
                        if layout.from_dwarf {
                            "its lock word, __nusers or __kind does not match"
                        } else {
                            "the program's DWARF does not describe pthread_mutex_t"
                        }
                    ));
                }
                let process_shared = kind == Some(Primitive::Mutex)
                    && (shared_futex || mutex_kind.is_some_and(|k| k & MUTEX_KIND_PSHARED != 0));
                e["primitive"] = serde_json::json!(kind.map_or("futex", Primitive::name));
                e["object_addr"] = serde_json::json!(uaddr);
                e["object_addr_hex"] = serde_json::json!(format!("0x{uaddr:x}"));
                let owner_tid = match kind {
                    Some(Primitive::Mutex | Primitive::LowLevelLock) => {
                        let what = if kind == Some(Primitive::Mutex) {
                            "mutex"
                        } else {
                            "lock"
                        };
                        e["on"] = serde_json::json!(format!("{what} {object} (0x{uaddr:x})"));
                        // A low-level lock has no owner field: only a mutex's is read.
                        owner.filter(|_| kind == Some(Primitive::Mutex))
                    }
                    Some(Primitive::Join) => {
                        let target = joined.or(tcb_of);
                        e["on"] = serde_json::json!(match target {
                            Some(t) => format!("thread {t}"),
                            None => format!("thread at {object} (0x{uaddr:x})"),
                        });
                        target
                    }
                    Some(Primitive::Condvar) => {
                        e["on"] = serde_json::json!(format!("condvar {object} (0x{uaddr:x})"));
                        None
                    }
                    Some(Primitive::Semaphore) => {
                        e["on"] = serde_json::json!(format!("semaphore {object} (0x{uaddr:x})"));
                        None
                    }
                    Some(Primitive::Rwlock) => {
                        e["on"] = serde_json::json!(format!("rwlock {object} (0x{uaddr:x})"));
                        e["note"] = serde_json::json!(
                            "rwlock owner not derived: the futex word does not say which rwlock field it is"
                        );
                        None
                    }
                    None => {
                        e["on"] = serde_json::json!(format!("futex {object} (0x{uaddr:x})"));
                        if !waits {
                            e["futex_op"] = serde_json::json!(op);
                            e["note"] = serde_json::json!(
                                "not a futex wait (a wake or unlock): it waits on nothing and owns no edge"
                            );
                        }
                        None
                    }
                };
                if process_shared {
                    e["process_shared"] = serde_json::json!(true);
                }
                if let Some(owner) = owner_tid {
                    e["owner_tid"] = serde_json::json!(owner);
                    if all.contains(&owner) {
                        edges.insert(tid, owner);
                    } else if kind == Some(Primitive::Mutex) {
                        // Not proof of an exit (#830): a tid is only looked up among this
                        // process's threads.
                        e["owner_not_in_target"] = serde_json::json!(true);
                        e["note"] = serde_json::json!(if process_shared {
                            format!(
                                "owner {owner} is not among the target's threads: a \
                                 process-shared mutex, so it may be a thread of another \
                                 process"
                            )
                        } else {
                            format!(
                                "owner {owner} is not among the target's threads: it may \
                                 have exited holding the lock (or its tid is now another \
                                 process's)"
                            )
                        });
                    }
                }
            } else if let Some(fd) = sc["fd"]["fd"].as_i64() {
                let target = sc["fd"]["target"].as_str().unwrap_or("?");
                e["on"] = serde_json::json!(format!("fd {fd} ({target})"));
            }
            entries.push(e);
        }
        // An owner that is not blocked holds the lock while it runs: a long critical
        // section or a livelock, not a deadlock.
        let mut waits_on_running = Vec::new();
        for e in &mut entries {
            let waiter = e["tid"].as_i64().unwrap_or(0) as i32;
            if let Some(owner) = edges.get(&waiter) {
                if running.contains(owner) {
                    e["waits_on_running"] = serde_json::json!(true);
                    waits_on_running.push(waiter);
                }
            }
        }
        let cycles = cycles(&edges);
        if let Some(want) = tids {
            entries.retain(|e| {
                e["tid"]
                    .as_i64()
                    .is_some_and(|t| want.contains(&(t as i32)))
            });
        }
        let go = resolver.resolve_str("runtime.main").is_ok();
        let mut out = serde_json::json!({
            "pid": listed["pid"],
            "threads": entries,
            "cycles": cycles,
            "deadlocked": !cycles.is_empty(),
            "waits_on_running": waits_on_running,
            "runtime": if go { "go" } else { "native" },
            "mutex_owner_offset": owner_offset,
            "mutex_owner_offset_from": owner_offset_from,
        });
        if go {
            out["note"] = serde_json::json!(
                "OS-thread census is not meaningful for Go: its threads are idle Ms parked in futex or epoll; goroutine census not implemented"
            );
        }
        Ok(out)
    }
}

/// One census call's unwinding caches: the `.eh_frame` rule and the location of each
/// address seen, shared by every thread unwound (they mostly run the same code).
struct Walk<'r> {
    resolver: &'r Resolver,
    rules: RefCell<HashMap<u64, Option<FrameRule>>>,
    locations: HashMap<(u64, bool), Option<Location>>,
    /// Whether the code at an address is an `rt_sigreturn` trampoline (#830): the same
    /// in every thread, so asked once per address.
    trampolines: HashMap<u64, bool>,
}

impl Walk<'_> {
    fn trampoline(&mut self, pc: u64, read_u64: &dyn Fn(u64) -> Option<u64>) -> bool {
        let resolver = self.resolver;
        *self
            .trampolines
            .entry(pc)
            .or_insert_with(|| super::unwind_regs::is_sigreturn_trampoline(resolver, read_u64, pc))
    }
}

/// Unwind `tid` as `backtrace` does: `frames` frames, and on (up to `MAX_FRAMES`) until
/// the first frame outside libc (`at`). Through signal frames too (#830): a handler's
/// return to its `rt_sigreturn` trampoline (glibc's `__restore_rt`) is followed into the
/// code the signal interrupted, from the kernel's frame, as `backtrace` follows it.
fn census_stack(tid: i32, walk: &mut Walk<'_>, shadow: &BTreeMap<u64, u8>, frames: usize) -> Stack {
    let mut stack = Stack {
        symbols: Vec::new(),
        labels: Vec::new(),
        at: None,
    };
    let Ok(regs) = read_user_regs(Pid::from_raw(tid)) else {
        return stack;
    };
    let t = Pid::from_raw(tid);
    let read_u64 = |addr: u64| read_u64_unpatched(t, shadow, addr);
    let resolver = walk.resolver;
    let (mut pc, mut sp, mut bp) = (regs.rip, regs.rsp, regs.rbp);
    let mut compat = regs.cs == super::unwind::USER32_CS;
    // The pc is where execution is (frame 0, code a signal interrupted, a trampoline
    // nothing called), not a return address: looked up as is.
    let mut exact = true;
    for depth in 0..MAX_FRAMES {
        if depth >= frames && stack.at.is_some() {
            break;
        }
        let loc = walk
            .locations
            .entry((pc, !exact))
            .or_insert_with(|| resolver.locate_frame(pc, if exact { 0 } else { depth }))
            .clone();
        let label = loc
            .as_ref()
            .map_or_else(|| format!("0x{pc:x}"), |l| l.label());
        if stack.at.is_none() && loc.as_ref().is_some_and(|l| !libc_module(&l.module)) {
            stack.at = Some(label.clone());
        }
        stack
            .symbols
            .push(loc.as_ref().and_then(|l| l.symbol.clone()));
        stack.labels.push(label);
        if walk.trampoline(pc, &read_u64) {
            let Some(f) = super::unwind_regs::signal_frame(&read_u64, sp) else {
                break;
            };
            if f.pc() < 0x1000 {
                break;
            }
            // Its sp may be anywhere (an alternate signal stack).
            (pc, sp, bp, exact) = (f.pc(), f.sp(), f.bp(), true);
            continue;
        }
        let rules = &walk.rules;
        let rule_at = |at: u64| {
            *rules
                .borrow_mut()
                .entry(at)
                .or_insert_with(|| resolver.frame_rule(at))
        };
        let Ok((ra, new_sp, new_bp, how)) = super::unwind::unwind_step_with(
            resolver, &rule_at, &read_u64, depth, pc, sp, bp, compat,
        ) else {
            break;
        };
        if ra < 0x1000 || new_sp <= sp {
            break;
        }
        compat |= how == super::unwind::FAR_CALL;
        exact = walk.trampoline(ra, &read_u64);
        (pc, sp, bp) = (ra, new_sp, new_bp);
    }
    stack
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tarjan_finds_cycles_and_self_waits() {
        let edges: BTreeMap<i32, i32> = [(1, 2), (2, 1), (3, 1), (4, 4), (5, 6), (6, 7)]
            .into_iter()
            .collect();
        assert_eq!(cycles(&edges), vec![vec![1, 2], vec![4]]);
        let ring: BTreeMap<i32, i32> = [(10, 11), (11, 12), (12, 10)].into_iter().collect();
        assert_eq!(cycles(&ring), vec![vec![10, 11, 12]]);
        assert!(cycles(&BTreeMap::new()).is_empty());
    }

    #[test]
    fn glibc_entry_points_name_the_primitive() {
        let syms = |names: &[&str]| -> Vec<Option<String>> {
            names.iter().map(|n| Some(n.to_string())).collect()
        };
        let p = |names: &[&str]| primitive_of_frames(&syms(names), 3);
        assert_eq!(
            p(&["__lll_lock_wait", "___pthread_mutex_lock", "worker"]),
            Some(Primitive::Mutex)
        );
        // A condvar re-taking its mutex waits on the mutex.
        assert_eq!(
            p(&["__lll_lock_wait", "___pthread_cond_wait", "worker"]),
            Some(Primitive::Mutex)
        );
        assert_eq!(
            p(&["__futex_abstimed_wait_common", "___pthread_cond_wait", "w"]),
            Some(Primitive::Condvar)
        );
        assert_eq!(
            p(&[
                "__futex_abstimed_wait_common",
                "__pthread_clockjoin_ex",
                "main"
            ]),
            Some(Primitive::Join)
        );
        assert_eq!(
            p(&["x", "__new_sem_wait_slow64", "y"]),
            Some(Primitive::Semaphore)
        );
        assert_eq!(
            p(&["__lll_lock_wait", "malloc"]),
            Some(Primitive::LowLevelLock)
        );
        assert_eq!(
            p(&["a", "b", "c", "pthread_mutex_lock"]),
            None,
            "past frames"
        );
    }

    // An unlock waking waiters is not a mutex wait, by its frames or by its futex op.
    #[test]
    fn unlocks_and_wakes_are_not_waits() {
        for unlock in [
            "pthread_mutex_unlock",
            "___pthread_mutex_unlock",
            "__pthread_mutex_unlock_usercnt",
            "__pthread_mutex_unlock_full",
            "pthread_rwlock_unlock",
            "__lll_unlock_wake",
        ] {
            assert_eq!(primitive_of_symbol(unlock), None, "{unlock}");
        }
        let syms = |names: &[&str]| -> Vec<Option<String>> {
            names.iter().map(|n| Some(n.to_string())).collect()
        };
        assert_eq!(
            primitive_of_frames(
                &syms(&["__lll_unlock_wake", "___pthread_mutex_unlock", "w"]),
                4
            ),
            None
        );
        for wait in [
            "FUTEX_WAIT",
            "FUTEX_WAIT_PRIVATE",
            "FUTEX_WAIT_BITSET_PRIVATE|FUTEX_CLOCK_REALTIME",
            "FUTEX_WAIT_REQUEUE_PI_PRIVATE",
            "FUTEX_LOCK_PI",
            "FUTEX_LOCK_PI2_PRIVATE",
        ] {
            assert!(is_futex_wait(wait), "{wait}");
        }
        for other in [
            "FUTEX_WAKE_PRIVATE",
            "FUTEX_WAKE_OP_PRIVATE",
            "FUTEX_UNLOCK_PI_PRIVATE",
            "FUTEX_TRYLOCK_PI",
            "FUTEX_CMP_REQUEUE_PRIVATE",
            "",
        ] {
            assert!(!is_futex_wait(other), "{other}");
        }
    }
}
