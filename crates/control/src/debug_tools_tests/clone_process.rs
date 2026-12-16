// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! A raw `clone()` that makes a process, not a thread (#777): with its own memory it is
//! released as a fork, never written through; sharing the memory it stays a task.

use super::*;

/// `cl <mode>`: the parent clones a child on its own stack, calls `probe(1)`, lets the
/// child go on, prints the bytes the child read at `probe` and `later` in the memory
/// it runs, calls `later(1)` and reaps it.
///
/// Modes (clone flags): `own0` (exit signal 0), `ownusr1` (SIGUSR1): own memory, a
/// clone event; `vm0`: `CLONE_VM`, exit signal 0, a clone event of a process sharing
/// the memory; `vmchld`: `CLONE_VM | SIGCHLD`, a fork event sharing the memory;
/// `threadchld`: a real thread (`CLONE_THREAD`) with exit signal SIGCHLD, a fork event.
/// In all but `vmchld` the child calls `probe(2)` before and `later(2)` after its read.
///
/// Other children, each a fork or vfork event the target keeps no task for (#777):
/// `vmexec` (`CLONE_VM | SIGCHLD`) execs `/bin/true` at once; `vmspin` (the same flags)
/// spins until the parent, past `probe(1)`, lets it end; `vforkthread`
/// (`CLONE_VM | CLONE_VFORK | CLONE_THREAD | CLONE_SIGHAND`) calls `probe(2)`, reads the
/// two bytes and calls `later(2)` while the parent waits in the vfork.
///
/// `vm0spin` (`CLONE_VM`, exit signal 0) is a clone event's child kept as a task (as
/// `vm0`) that spins like `vmspin`: it is running in its own thread group when the
/// parent hits `probe` (#810).
///
/// `vm0exitgroup` (the same flags) calls `exit_group(7)` at once, and the parent reaps
/// it before `probe(1)`; `vm0spinexitgroup` spins like `vm0spin` and then calls
/// `exit_group(7)`, while the parent goes on to `later(1)` and reaps it. Either
/// `exit_group` ends the child's own thread group only, not the target (#810).
const CLONE_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

volatile int hits, stop_spin;
int go[2], done[2];
unsigned char vfork_read[2];
static char stack[256 * 1024] __attribute__((aligned(16)));

/* Atomic: parent and child (sharing the memory) can be in these at once. */
__attribute__((noinline)) void probe(int who) { __atomic_fetch_add(&hits, who, __ATOMIC_SEQ_CST); }
__attribute__((noinline)) void later(int who) { __atomic_fetch_add(&hits, who, __ATOMIC_SEQ_CST); }

static int child_main(void *arg) {
    int calls = (int)(long)arg;
    char c;
    if (calls)
        probe(2);
    if (read(go[0], &c, 1) != 1)
        return 3;
    unsigned char own[2] = {*(volatile unsigned char *)probe, *(volatile unsigned char *)later};
    if (calls)
        later(2);
    write(done[1], own, 2);
    return 0;
}

static int exec_main(void *arg) {
    (void)arg;
    execl("/bin/true", "true", (char *)0);
    return 9;
}

static int spin_main(void *arg) {
    (void)arg;
    while (!stop_spin)
        ;
    return 0;
}

static int exitgroup_main(void *arg) {
    if (arg)
        while (!stop_spin)
            ;
    syscall(SYS_exit_group, 7);
    return 0;
}

static int vfork_main(void *arg) {
    (void)arg;
    probe(2);
    vfork_read[0] = *(volatile unsigned char *)probe;
    vfork_read[1] = *(volatile unsigned char *)later;
    later(2);
    return 0;
}

static void on_usr1(int sig) { (void)sig; }

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "own0";
    int flags = 0, calls = 1;
    int (*fn)(void *) = child_main;
    if (!strcmp(mode, "ownusr1"))
        flags = SIGUSR1;
    else if (!strcmp(mode, "vm0"))
        flags = CLONE_VM;
    else if (!strcmp(mode, "vmchld")) {
        flags = CLONE_VM | SIGCHLD;
        calls = 0;
    } else if (!strcmp(mode, "threadchld"))
        flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD |
                CLONE_SYSVSEM | SIGCHLD;
    else if (!strcmp(mode, "vmexec")) {
        flags = CLONE_VM | SIGCHLD;
        fn = exec_main;
    } else if (!strcmp(mode, "vmspin")) {
        flags = CLONE_VM | SIGCHLD;
        fn = spin_main;
    } else if (!strcmp(mode, "vm0spin")) {
        flags = CLONE_VM;
        fn = spin_main;
    } else if (!strcmp(mode, "vm0exitgroup")) {
        flags = CLONE_VM;
        fn = exitgroup_main;
        calls = 0;
    } else if (!strcmp(mode, "vm0spinexitgroup")) {
        flags = CLONE_VM;
        fn = exitgroup_main;
    } else if (!strcmp(mode, "vforkthread")) {
        flags = CLONE_VM | CLONE_VFORK | CLONE_THREAD | CLONE_SIGHAND;
        fn = vfork_main;
    }
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, 0);
    if (pipe(go) || pipe(done))
        return 2;
    int pid = clone(fn, stack + sizeof stack, flags, (void *)(long)calls);
    if (pid < 0) {
        perror("clone");
        return 2;
    }
    printf("child pid %d\n", pid);
    fflush(stdout);
    int st = 0;
    if (fn == exitgroup_main && !calls) {
        if (waitpid(pid, &st, __WALL) != pid)
            return 6;
        printf("child exit %d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
        fflush(stdout);
    }
    probe(1);
    if (fn == child_main) {
        write(go[1], "x", 1);
        unsigned char own[2] = {0, 0};
        if (read(done[0], own, 2) != 2)
            return 4;
        printf("child read %02x %02x\n", own[0], own[1]);
    } else if (fn == vfork_main)
        printf("child read %02x %02x\n", vfork_read[0], vfork_read[1]);
    else if (fn == spin_main || fn == exitgroup_main)
        stop_spin = 1;
    fflush(stdout);
    later(1);
    /* A thread is not waited for: it ends with the process (or has ended, vfork). */
    if (fn == exitgroup_main) {
        if (calls) {
            if (waitpid(pid, &st, __WALL) != pid)
                return 6;
            printf("child exit %d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
        }
    } else if (!(flags & CLONE_THREAD) &&
               (waitpid(pid, &st, __WALL) != pid || !WIFEXITED(st) || WEXITSTATUS(st)))
        printf("child status %x\n", st);
    printf("hits %d\n", hits);
    return 0;
}
"#;

/// One run of `cl <mode>` with a breakpoint on `probe` from the start and one on
/// `later` set at the first stop: every breakpoint hit (function, tid), the target's
/// stdout, and the byte at `later` in the target's memory right after that plant.
struct Run {
    pid: i64,
    hits: Vec<(String, i64)>,
    stdout: String,
    later_byte: Option<u8>,
    /// Every `stop_reason`, in order.
    stops: Vec<Value>,
}

async fn run(mode: &str) -> Run {
    let (state, _root) = pthread_state(&format!("clone-process-{mode}"), "cl", CLONE_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "cl", "args": [mode] })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "probe" })).await;
    let mut run = Run {
        pid,
        hits: Vec::new(),
        stdout: String::new(),
        later_byte: None,
        stops: Vec::new(),
    };
    let mut later_set = false;
    for _ in 0..20 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        run.stops.push(reason.clone());
        run.stdout
            .push_str(text(&reason["output"]["stdout"]["text"]));
        match text(&reason["kind"]) {
            "breakpoint" => {
                let func = text(&reason["location"])
                    .split(['+', ' '])
                    .next()
                    .unwrap_or("")
                    .to_string();
                run.hits.push((func, reason["tid"].as_i64().unwrap_or(pid)));
                if !later_set {
                    later_set = true;
                    let bp = tool(&state, "set_breakpoint", json!({ "addr": "later" })).await;
                    let addr = bp["addr"].as_u64().unwrap();
                    run.later_byte = raw_target_bytes(pid, addr, 1).map(|b| b[0]);
                }
            }
            "signal" | "exiting" => {}
            "exited" => return run,
            _ => panic!("{mode}: unexpected stop {stop}"),
        }
    }
    panic!("{mode}: no exit after 20 stops: {:?}", run.hits);
}

/// The two bytes the child read, as printed.
fn child_read(run: &Run) -> Vec<String> {
    let line = run
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("child read "))
        .unwrap_or_else(|| panic!("no child read line: {}", run.stdout));
    line.split_whitespace().map(str::to_string).collect()
}

/// A process with its own memory is released like a fork: both breakpoints hit in the
/// parent only, the one set after the clone went into the parent's memory, and the
/// child's copy holds neither int3.
async fn assert_released_as_fork(mode: &str) {
    let run = run(mode).await;
    let expected = vec![
        ("probe".to_string(), run.pid),
        ("later".to_string(), run.pid),
    ];
    assert_eq!(run.hits, expected, "{mode}: {}", run.stdout);
    assert_eq!(run.later_byte, Some(0xCC), "{mode}: int3 not in the parent");
    // Its copy: the int3 of `probe` taken out at the release, none ever put at `later`.
    let read = child_read(&run);
    assert!(read.iter().all(|b| b != "cc"), "{mode}: {}", run.stdout);
    // The child's hits is its own copy: the parent counts only its own calls.
    assert!(run.stdout.contains("hits 2"), "{mode}: {}", run.stdout);
    assert!(
        !run.stdout.contains("child status"),
        "{mode}: {}",
        run.stdout
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_without_vm_exit_signal_0_is_released_as_a_fork() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_released_as_fork("own0").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_without_vm_exit_signal_sigusr1_is_released_as_a_fork() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_released_as_fork("ownusr1").await;
}

/// A child kept as a traced task: parent and child each hit both breakpoints (the
/// child's stepped off like a thread's), and the child read the planted int3s.
async fn assert_both_hit(mode: &str) {
    let run = run(mode).await;
    let by = |func: &str, parent: bool| {
        run.hits
            .iter()
            .filter(|(f, t)| f == func && (*t == run.pid) == parent)
            .count()
    };
    for (func, parent) in [
        ("probe", true),
        ("probe", false),
        ("later", true),
        ("later", false),
    ] {
        assert_eq!(
            by(func, parent),
            1,
            "{mode} {func} parent={parent}: {:?} {}",
            run.hits,
            run.stdout
        );
    }
    assert_eq!(run.later_byte, Some(0xCC), "{mode}");
    // Shared memory: the child read the planted int3s.
    assert_eq!(
        child_read(&run),
        ["cc", "cc"].map(String::from),
        "{mode}: {}",
        run.stdout
    );
    assert!(run.stdout.contains("hits 6"), "{mode}: {}", run.stdout);
    assert!(
        !run.stdout.contains("child status"),
        "{mode}: {}",
        run.stdout
    );
}

/// `CLONE_VM` without `CLONE_THREAD`: the child runs in the target's memory, so it stays
/// a traced task and its hits are stepped off like a thread's; the parent's hits work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vm_process_stays_a_task_and_both_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_both_hit("vm0").await;
}

/// A real thread made with exit signal SIGCHLD is a fork event: it must stay a task, or
/// its first int3 kills the whole target with SIGTRAP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_thread_with_sigchld_is_a_thread() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_both_hit("threadchld").await;
}

/// The pid the fixture printed for its child.
fn child_pid(run: &Run) -> i32 {
    run.stdout
        .lines()
        .find_map(|l| l.strip_prefix("child pid "))
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("no child pid line: {}", run.stdout))
}

/// A fork or vfork event's child the target keeps no task for: only the parent hits, no
/// stop waits on the child, the target exits 0 with its child reaped (#777, round 3).
async fn assert_parent_only(mode: &str, total_hits: u32) -> Run {
    let run = run(mode).await;
    let expected = vec![
        ("probe".to_string(), run.pid),
        ("later".to_string(), run.pid),
    ];
    assert_eq!(run.hits, expected, "{mode}: {}", run.stdout);
    for stop in &run.stops {
        assert!(
            stop.get("unstopped_tids").is_none(),
            "{mode}: a stop waited on the child: {stop}"
        );
    }
    let last = run.stops.last().unwrap();
    assert_eq!(last["exit_code"], 0, "{mode}: {last}");
    assert!(
        run.stdout.contains(&format!("hits {total_hits}")),
        "{mode}: {}",
        run.stdout
    );
    assert!(
        !run.stdout.contains("child status"),
        "{mode}: {}",
        run.stdout
    );
    let child = child_pid(&run);
    let gone = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while Path::new(&format!("/proc/{child}")).exists() {
        assert!(
            std::time::Instant::now() < gone,
            "{mode}: child {child} left: {:?}",
            std::fs::read_to_string(format!("/proc/{child}/status"))
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    run
}

/// A `CLONE_VM | SIGCHLD` child that execs is released: its exec is not the target's,
/// so no breakpoint is re-planted from the new image.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vm_sigchld_child_that_execs_is_released() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let run = assert_parent_only("vmexec", 2).await;
    for stop in &run.stops {
        assert!(
            !stop.to_string().contains("\"exec\""),
            "the child's exec reported as the target's: {stop}"
        );
    }
}

/// A spinning `CLONE_VM | SIGCHLD` child is released: stops do not wait to stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vm_sigchld_spinning_child_is_released() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_parent_only("vmspin", 2).await;
}

/// A `CLONE_VM` child kept as a task is in its own thread group: the all-stop at the
/// parent's hit stops it too (`tgkill` with its own tgid), so the hit is reported at
/// once, with no thread left unstopped (#810, the `vm0` flake).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vm_running_child_is_stopped_with_the_parent() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_parent_only("vm0spin", 2).await;
}

/// A `CLONE_VM` child kept as a task calls `exit_group`: that ends its own thread
/// group, not the target. No `exiting` stop is reported for it, and the parent goes on:
/// it reaps the child (exit 7), both its breakpoints hit, and it exits 0 at once
/// (#810). Before, the child's exit was the target's `exiting` stop, followed ~5 s
/// later by `exited` with the parent's hits and output lost.
async fn assert_child_exit_group_is_its_own(mode: &str) {
    let started = std::time::Instant::now();
    let run = assert_parent_only(mode, 2).await;
    let took = started.elapsed();
    for stop in &run.stops {
        if text(&stop["kind"]) == "exiting" {
            assert_eq!(
                stop["tid"], run.pid,
                "{mode}: the child's exit as the target's: {stop}"
            );
        }
    }
    assert!(
        run.stdout.contains("child exit 7"),
        "{mode}: {}",
        run.stdout
    );
    assert!(
        took < std::time::Duration::from_secs(4),
        "{mode}: took {took:?}: {:?}",
        run.stops
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vm_child_exit_group_before_the_parents_hits_ends_only_the_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_child_exit_group_is_its_own("vm0exitgroup").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vm_child_exit_group_between_the_parents_hits_ends_only_the_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    assert_child_exit_group_is_its_own("vm0spinexitgroup").await;
}

/// `CLONE_VFORK | CLONE_THREAD` keeps the vfork path: the child runs with the int3s
/// lifted while the parent waits, and nothing wedges.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vfork_thread_keeps_the_vfork_path() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let run = assert_parent_only("vforkthread", 6).await;
    let read = child_read(&run);
    assert!(read.iter().all(|b| b != "cc"), "{}", run.stdout);
}

/// `clone(CLONE_VM | SIGCHLD)` is a fork event of a process in the target's memory:
/// releasing it must not restore the original bytes there, or the parent's
/// breakpoints are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_vm_sigchld_fork_keeps_the_parents_breakpoints() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let run = run("vmchld").await;
    let expected = vec![
        ("probe".to_string(), run.pid),
        ("later".to_string(), run.pid),
    ];
    assert_eq!(run.hits, expected, "{}", run.stdout);
    assert_eq!(
        child_read(&run),
        ["cc", "cc"].map(String::from),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("hits 2"), "{}", run.stdout);
}

/// #525 / #777: a step-off whose re-plant through `mem_task` gets ESRCH (that task just
/// ended) plants through another stopped thread instead of reaping the group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_off_replant_esrch_retries_through_another_stopped_thread() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("step-off-replant-esrch").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["kind"], "breakpoint", "{first}");
    let hook = || {
        *crate::debug::REPLANT_ESRCH_ONCE_FOR
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    };
    *crate::debug::REPLANT_ESRCH_ONCE_FOR.lock().unwrap() = Some(pid);
    let second = cont(&state).await;
    assert_eq!(hook(), None, "the step-off never re-planted: {second}");
    assert_eq!(second["stop_reason"]["kind"], "breakpoint", "{second}");
    assert_ne!(
        second["stop_reason"]["tid"], first["stop_reason"]["tid"],
        "{second}"
    );
    let mut end = cont(&state).await;
    let mut stdout = text(&end["stop_reason"]["output"]["stdout"]["text"]).to_string();
    if end["stop_reason"]["kind"] == "exiting" {
        end = cont(&state).await;
        stdout.push_str(text(&end["stop_reason"]["output"]["stdout"]["text"]));
    }
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert_eq!(stdout, "shared=3\n", "{end}");
}

/// `cs <mode>`: the parent clones a `CLONE_VM` child (exit signal 0, kept as a task in
/// its own thread group), calls `probe(1)`, lets the child go on, reaps it, prints its
/// status, calls `later(1)` and exits 0. The child, once let go, dies of a signal it
/// is stepped through (#810):
/// - `selfkill`: `kill(getpid(), SIGKILL)` from the `syscall` at `killer`;
/// - `segv`: a store to address 0;
/// - `thrsegv`: a thread the child made (`CLONE_THREAD`, in the child's group) stores
///   to address 0, which takes the child's whole group, the child included.
const STEP_DEATH_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

volatile int go, thr_up, hits;
const char *mode;

__attribute__((noinline)) void probe(int who) { __atomic_fetch_add(&hits, who, __ATOMIC_SEQ_CST); }
__attribute__((noinline)) void later(int who) { __atomic_fetch_add(&hits, who, __ATOMIC_SEQ_CST); }

/* The `syscall` instruction a breakpoint stops the child on. */
__attribute__((naked, noinline)) void killer(void) { __asm__ volatile("syscall\n\tret"); }
/* System call `nr` (a, b) made by `killer`, below the red zone. */
static void sys_via_killer(long nr, long a, long b) {
    register long rax __asm__("rax") = nr;
    register long rdi __asm__("rdi") = a;
    register long rsi __asm__("rsi") = b;
    __asm__ volatile("sub $256, %%rsp\n\tcall killer\n\tadd $256, %%rsp"
                     : "+r"(rax)
                     : "r"(rdi), "r"(rsi)
                     : "rcx", "r11", "memory");
}

static void *stk(void) {
    char *s = mmap(0, 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK,
                   -1, 0);
    return s + (1 << 20);
}

static int thr_main(void *arg) {
    (void)arg;
    thr_up = 1;
    while (!go)
        ;
    *(volatile int *)0 = 0;
    for (;;)
        ;
}

static int child_main(void *arg) {
    (void)arg;
    if (!strcmp(mode, "thrsegv")) {
        clone(thr_main, stk(), CLONE_VM | CLONE_THREAD | CLONE_SIGHAND | CLONE_FS | CLONE_FILES,
              0);
        for (;;)
            ;
    }
    while (!go)
        ;
    if (!strcmp(mode, "selfkill"))
        sys_via_killer(SYS_kill, syscall(SYS_getpid), SIGKILL);
    else
        *(volatile int *)0 = 0;
    for (;;)
        ;
}

int main(int argc, char **argv) {
    mode = argc > 1 ? argv[1] : "segv";
    setvbuf(stdout, 0, _IONBF, 0);
    pid_t c = clone(child_main, stk(), CLONE_VM, 0);
    if (c < 0)
        return 2;
    if (!strcmp(mode, "thrsegv"))
        while (!thr_up)
            ;
    probe(1);
    go = 1;
    int st = 0;
    pid_t w = waitpid(c, &st, __WALL);
    printf("child waited %d signal %d\n", w == c, WIFSIGNALED(st) ? WTERMSIG(st) : 0);
    later(1);
    printf("hits %d\n", hits);
    return 0;
}
"#;

/// A `CLONE_VM` child kept as a task, or a thread of it, stepped through its own death
/// by a signal: the step ends as that thread's (`thread_exited`), at once, not as the
/// target's death after a wait on the live parent. The parent then hits `later`, reaps
/// the child and exits 0 (#810).
async fn assert_step_through_child_death(mode: &str, stop_at_exit: &str, signal: i32) {
    let run = format!("{mode}/{stop_at_exit}");
    let (state, _root) = pthread_state(
        &format!("clone-step-death-{mode}-{stop_at_exit}"),
        "cs",
        STEP_DEATH_FIXTURE,
    )
    .await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "cs", "args": [mode], "stop_at_exit": stop_at_exit }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "probe" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{run}: {stop}");
    assert_eq!(stop["stop_reason"]["tid"], pid, "{run}: {stop}");
    let mut stdout = text(&stop["stop_reason"]["output"]["stdout"]["text"]).to_string();
    tool(&state, "set_breakpoint", json!({ "addr": "later" })).await;
    if mode == "selfkill" {
        tool(&state, "set_breakpoint", json!({ "addr": "killer" })).await;
    }
    // The child (or its thread) stops before its death: on `killer`, or at the fault.
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    stdout.push_str(text(&reason["output"]["stdout"]["text"]));
    let doomed = reason["tid"].as_i64().unwrap();
    assert_ne!(doomed, pid, "{run}: {stop}");
    if mode == "selfkill" {
        assert_eq!(reason["kind"], "breakpoint", "{run}: {stop}");
        assert!(
            text(&reason["location"]).starts_with("killer"),
            "{run}: {stop}"
        );
    } else {
        assert_eq!(reason["kind"], "signal", "{run}: {stop}");
        assert_eq!(reason["signal"], "SIGSEGV", "{run}: {stop}");
    }
    let started = std::time::Instant::now();
    let step = tool(&state, "step", json!({})).await;
    let took = started.elapsed();
    let reason = &step["stop_reason"];
    stdout.push_str(text(&reason["output"]["stdout"]["text"]));
    assert_eq!(reason["kind"], "thread_exited", "{run}: {step}");
    assert_eq!(reason["tid"], doomed, "{run}: {step}");
    assert!(
        took < std::time::Duration::from_secs(3),
        "{run}: the step took {took:?}"
    );
    // The parent lives on: its `later`, then its own end.
    let mut kinds = Vec::new();
    for _ in 0..6 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        stdout.push_str(text(&reason["output"]["stdout"]["text"]));
        let kind = text(&reason["kind"]).to_string();
        if kind == "breakpoint" {
            assert_eq!(reason["tid"], pid, "{run}: {stop}");
            assert!(
                text(&reason["location"]).starts_with("later"),
                "{run}: {stop}"
            );
        }
        if kind == "exiting" {
            assert_eq!(reason["tid"], pid, "{run}: {stop}");
        }
        kinds.push(kind.clone());
        if kind == "exited" {
            assert_eq!(reason["exit_code"], 0, "{run}: {stop}");
            break;
        }
    }
    let expected: &[&str] = match stop_at_exit {
        "never" => &["breakpoint", "exited"],
        _ => &["breakpoint", "exiting", "exited"],
    };
    assert_eq!(kinds, expected, "{run}: {stdout}");
    assert!(
        stdout.contains(&format!("child waited 1 signal {signal}\n")) && stdout.contains("hits 2"),
        "{run}: {stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stepping_a_clone_vm_child_through_its_sigkill_ends_only_the_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for stop_at_exit in ["process", "never"] {
        assert_step_through_child_death("selfkill", stop_at_exit, libc::SIGKILL).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stepping_a_clone_vm_child_through_its_sigsegv_ends_only_the_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for stop_at_exit in ["process", "never"] {
        assert_step_through_child_death("segv", stop_at_exit, libc::SIGSEGV).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stepping_a_clone_vm_childs_thread_through_its_sigsegv_ends_only_the_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for stop_at_exit in ["process", "never"] {
        assert_step_through_child_death("thrsegv", stop_at_exit, libc::SIGSEGV).await;
    }
}
