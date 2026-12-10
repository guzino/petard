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

use super::*;
use std::collections::BTreeSet;

/// Frames unwound per thread to find the user code it waits in (`at`).
const MAX_FRAMES: usize = 16;
/// `pthread_mutex_t.__data.__owner` in glibc on x86_64.
const MUTEX_OWNER_FALLBACK: u64 = 8;
/// `FUTEX_TID_MASK`: the owner's tid in a PI futex word.
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;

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
        let listed = self.list_threads_with(false)?;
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
        let (owner_offset, owner_offset_from) = match resolver
            .main_module_path()
            .ok()
            .and_then(|path| {
                crate::symbols::type_layout_live(&path, "pthread_mutex_t", 1, None).ok()
            })
            .and_then(|(_, _, members)| {
                members
                    .into_iter()
                    .find(|m| m.name == "__data.__owner")
                    .and_then(|m| m.offset)
            }) {
            Some(off) => (off, "dwarf"),
            None => (MUTEX_OWNER_FALLBACK, "glibc_x86_64"),
        };
        let read_u32 = |addr: u64| {
            let mut b = [0u8; 4];
            read_proc_mem(via, addr, &mut b)
                .ok()
                .map(|()| u32::from_ne_bytes(b))
        };
        let mut entries: Vec<Value> = Vec::new();
        let mut edges = BTreeMap::new();
        let mut running = BTreeSet::new();
        for row in &rows {
            let Some(tid) = row["tid"].as_i64().map(|t| t as i32) else {
                continue;
            };
            let stack = self.census_stack(tid, &resolver, &shadow);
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
                let class = self.classify_with(uaddr, &regions, &resolver).ok();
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
                let owner_word = if pi {
                    read_u32(uaddr).map(|w| w & FUTEX_TID_MASK)
                } else {
                    read_u32(uaddr + owner_offset)
                };
                let owner = owner_word.map(|w| w as i32).filter(|w| *w > 0);
                let kind = match named {
                    _ if !waits => None,
                    Some(k) => Some(k),
                    None if joined.is_some() => Some(Primitive::Join),
                    None if pi || owner.is_some_and(|o| all.contains(&o)) => Some(Primitive::Mutex),
                    None => None,
                };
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
                if let Some(owner) = owner_tid {
                    e["owner_tid"] = serde_json::json!(owner);
                    if all.contains(&owner) {
                        edges.insert(tid, owner);
                    } else if kind == Some(Primitive::Mutex) {
                        e["owner_exited"] = serde_json::json!(true);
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

    /// Unwind `tid` up to `MAX_FRAMES` frames, as `backtrace` does.
    fn census_stack(&self, tid: i32, resolver: &Resolver, shadow: &BTreeMap<u64, u8>) -> Stack {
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
        let (mut pc, mut sp, mut bp) = (regs.rip, regs.rsp, regs.rbp);
        for depth in 0..MAX_FRAMES {
            let loc = resolver.locate_frame(pc, depth);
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
            let Ok((ra, new_sp, new_bp, _)) =
                super::unwind::unwind_step(resolver, &read_u64, depth, pc, sp, bp)
            else {
                break;
            };
            if ra < 0x1000 || new_sp <= sp {
                break;
            }
            (pc, sp, bp) = (ra, new_sp, new_bp);
        }
        stack
    }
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
