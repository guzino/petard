// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `thread_census` (#456): lock owners and wait-for cycles across threads.

use super::*;

/// `worker_a` and `worker_b` deadlock ABBA on `g_a` and `g_b`. `spinner` holds `g_c` and
/// spins; `contender` waits for `g_c` (contended, not deadlocked). `cond_waiter` waits
/// on `g_cond` forever; `reader` blocks in `read` on an empty pipe. `main` joins
/// `worker_a`, which never ends.
const CENSUS_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>

pthread_mutex_t g_a = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t g_b = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t g_c = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t g_cm = PTHREAD_MUTEX_INITIALIZER;
pthread_cond_t g_cond = PTHREAD_COND_INITIALIZER;
volatile int c_held = 0;
volatile unsigned long spins = 0;
int fds[2];

static void *worker_a(void *x) {
    pthread_mutex_lock(&g_a);
    usleep(100000);
    pthread_mutex_lock(&g_b);
    return x;
}

static void *worker_b(void *x) {
    pthread_mutex_lock(&g_b);
    usleep(100000);
    pthread_mutex_lock(&g_a);
    return x;
}

static void *spinner(void *x) {
    pthread_mutex_lock(&g_c);
    c_held = 1;
    for (;;) spins++;
    return x;
}

static void *contender(void *x) {
    while (!c_held) usleep(1000);
    pthread_mutex_lock(&g_c);
    return x;
}

static void *cond_waiter(void *x) {
    pthread_mutex_lock(&g_cm);
    pthread_cond_wait(&g_cond, &g_cm);
    return x;
}

static void *reader(void *x) {
    char c;
    read(fds[0], &c, 1);
    return x;
}

int main(void) {
    pthread_t a, b, s, c, w, r;
    pipe(fds);
    pthread_create(&a, 0, worker_a, 0);
    pthread_create(&b, 0, worker_b, 0);
    pthread_create(&s, 0, spinner, 0);
    pthread_create(&c, 0, contender, 0);
    pthread_create(&w, 0, cond_waiter, 0);
    pthread_create(&r, 0, reader, 0);
    usleep(300000);
    pthread_join(a, 0);
    return 0;
}
"#;

/// The census row whose `at` (first frame outside libc) is in `function`.
fn row_in<'a>(census: &'a Value, function: &str) -> &'a Value {
    census["threads"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|r| r["at"].as_str().is_some_and(|at| at.starts_with(function)))
        })
        .unwrap_or_else(|| panic!("no thread at {function}: {census}"))
}

fn tid_of(row: &Value) -> i64 {
    row["tid"].as_i64().expect("tid")
}

// #456: one call names every wait and its owner, finds the ABBA cycle and nothing
// else, tells a contended lock held by a running thread from a deadlock, and names a
// condvar wait, a join (with the joined tid) and a read on a pipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_census_finds_abba_cycle_and_names_waits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-thread-census", "census", CENSUS_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "census" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let stop = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");

    let census = tool(&state, "thread_census", json!({})).await;
    let a = row_in(&census, "worker_a");
    let b = row_in(&census, "worker_b");
    let (ta, tb) = (tid_of(a), tid_of(b));

    // ABBA: both waits, both owners and the one cycle.
    for (row, lock, owner) in [(a, "g_b", tb), (b, "g_a", ta)] {
        assert_eq!(row["blocked_in"], "futex", "{census}");
        assert_eq!(row["primitive"], "mutex", "{census}");
        assert!(
            row["on"]
                .as_str()
                .is_some_and(|on| on.starts_with(&format!("mutex {lock} "))),
            "{census}"
        );
        assert_eq!(row["owner_tid"].as_i64(), Some(owner), "{census}");
    }
    let mut cycle = vec![ta, tb];
    cycle.sort_unstable();
    assert_eq!(
        census["cycles"],
        json!([cycle]),
        "only the ABBA cycle: {census}"
    );
    assert_eq!(census["deadlocked"], true, "{census}");
    assert_eq!(census["runtime"], "native", "{census}");

    // A contended lock whose owner runs: waits_on_running, no cycle.
    let spinner = row_in(&census, "spinner");
    let contender = row_in(&census, "contender");
    assert_eq!(spinner["running"], true, "{census}");
    assert!(spinner["blocked_in"].is_null(), "{census}");
    assert_eq!(contender["primitive"], "mutex", "{census}");
    assert!(
        contender["on"]
            .as_str()
            .is_some_and(|on| on.starts_with("mutex g_c ")),
        "{census}"
    );
    assert_eq!(
        contender["owner_tid"].as_i64(),
        Some(tid_of(spinner)),
        "{census}"
    );
    assert_eq!(contender["waits_on_running"], true, "{census}");
    assert_eq!(
        census["waits_on_running"],
        json!([tid_of(contender)]),
        "{census}"
    );

    // A condvar wait (no owner), a join on worker_a, a read on a pipe.
    let waiter = row_in(&census, "cond_waiter");
    assert_eq!(waiter["primitive"], "condvar", "{census}");
    assert!(
        waiter["on"]
            .as_str()
            .is_some_and(|on| on.contains("g_cond")),
        "{census}"
    );
    assert!(waiter["owner_tid"].is_null(), "{census}");
    let main = census["threads"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["tid"].as_i64() == Some(pid)))
        .unwrap_or_else(|| panic!("main thread: {census}"));
    assert_eq!(main["primitive"], "pthread_join", "{census}");
    assert_eq!(main["on"], format!("thread {ta}"), "{census}");
    assert_eq!(main["owner_tid"].as_i64(), Some(ta), "{census}");
    let reader = row_in(&census, "reader");
    assert_eq!(reader["blocked_in"], "read", "{census}");
    assert!(
        reader["on"]
            .as_str()
            .is_some_and(|on| on.starts_with("fd ") && on.contains("pipe:")),
        "{census}"
    );

    // tids limits the rows, not the graph; an unknown tid is refused.
    let one = tool(&state, "thread_census", json!({ "tids": [ta] })).await;
    assert_eq!(one["threads"].as_array().map(Vec::len), Some(1), "{one}");
    assert_eq!(one["cycles"], json!([cycle]), "{one}");
    let err = call_tool("thread_census", json!({ "tids": [999_999_999] }), &state)
        .await
        .expect_err("unknown tid");
    assert!(format!("{err:#}").contains("999999999"), "{err:#}");
    // frames: a non-integer or negative value is refused, a large one clamped.
    for bad in [json!(-1), json!("x"), json!(2.5)] {
        let err = call_tool("thread_census", json!({ "frames": bad }), &state)
            .await
            .expect_err("bad frames");
        assert!(
            format!("{err:#}").contains("frames must be"),
            "{bad}: {err:#}"
        );
    }
    let wide = tool(&state, "thread_census", json!({ "frames": 1000 })).await;
    assert_eq!(wide["cycles"], json!([cycle]), "{wide}");
    tool(&state, "reset", json!({})).await;
}

/// 260 threads wait on `g_m`, which `main` holds while it sleeps.
const MANY_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>

pthread_mutex_t g_m = PTHREAD_MUTEX_INITIALIZER;

static void *waiter(void *x) {
    pthread_mutex_lock(&g_m);
    return x;
}

int main(void) {
    pthread_t t[260];
    pthread_mutex_lock(&g_m);
    for (int i = 0; i < 260; i++) pthread_create(&t[i], 0, waiter, 0);
    sleep(100);
    return 0;
}
"#;

// #830, 1: a census of 261 threads costs about one list_threads, not 16 ms a thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_census_of_261_threads_is_fast() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-thread-census-many", "many", MANY_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "many" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let stop = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");

    let t0 = std::time::Instant::now();
    let census = tool(&state, "thread_census", json!({ "frames": 16 })).await;
    let took = t0.elapsed();
    eprintln!("thread_census of 261 threads: {took:?}");
    let rows = census["threads"].as_array().expect("threads");
    assert_eq!(rows.len(), 261, "{census}");
    let waiting = rows
        .iter()
        .filter(|r| r["primitive"] == "mutex" && r["owner_tid"].as_i64() == Some(pid))
        .count();
    assert_eq!(waiting, 260, "every waiter names main as the owner");
    // Generous: about 4 s before #830, about 60 ms after.
    assert!(
        took < std::time::Duration::from_millis(1000),
        "took {took:?}"
    );
    tool(&state, "reset", json!({})).await;
}

/// Owners `thread_census` must not overstate (#830, 3):
/// - `main` waits on `g_x`, locked by `quitter`, which exited holding it;
/// - `shared_waiter` waits on a process-shared mutex a forked child holds;
/// - `fake_waiter` waits (raw futex, no glibc frame) on a word of `g_fake` whose +8 names
///   the `holder` thread, but which is no locked mutex;
/// - `raw_waiter` waits (raw futex) on `g_held`, which `holder` really holds;
/// - `array_waiter` waits (raw futex) on the lock word of a `{lock, count, owner, flags}`
///   array element set to 1 with `holder`'s tid as owner: `__kind`'s offset reads the
///   next element's lock (0, a valid kind), but `__nusers` reads its flags, 0 (#830).
const OWNERS_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <linux/futex.h>
#include <pthread.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

pthread_mutex_t g_x = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t g_held = PTHREAD_MUTEX_INITIALIZER;
struct { int word; int pad; int owner; int rest[7]; } g_fake;
struct raw_futex { int lock, count, owner, flags; } g_futexes[2];
pthread_mutex_t *g_shared;
volatile int holder_tid;

static void *quitter(void *x) {
    pthread_mutex_lock(&g_x);
    return x;
}

static void *holder(void *x) {
    pthread_mutex_lock(&g_held);
    holder_tid = syscall(SYS_gettid);
    for (;;) sleep(1);
    return x;
}

static void *fake_waiter(void *x) {
    while (!holder_tid) usleep(1000);
    g_fake.owner = holder_tid;
    syscall(SYS_futex, &g_fake.word, FUTEX_WAIT_PRIVATE, 0, 0, 0, 0);
    return x;
}

static void *array_waiter(void *x) {
    while (!holder_tid) usleep(1000);
    g_futexes[0].owner = holder_tid;
    g_futexes[0].lock = 1;
    syscall(SYS_futex, &g_futexes[0].lock, FUTEX_WAIT_PRIVATE, 1, 0, 0, 0);
    return x;
}

static void *raw_waiter(void *x) {
    while (!holder_tid) usleep(1000);
    syscall(SYS_futex, &g_held.__data.__lock, FUTEX_WAIT_PRIVATE, 1, 0, 0, 0);
    return x;
}

static void *shared_waiter(void *x) {
    pthread_mutex_lock(g_shared);
    return x;
}

int main(void) {
    pthread_t q, h, f, r, s, a;
    int ready[2];
    pipe(ready);
    g_shared = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    pthread_mutexattr_t attr;
    pthread_mutexattr_init(&attr);
    pthread_mutexattr_setpshared(&attr, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(g_shared, &attr);
    if (fork() == 0) {
        pthread_mutex_lock(g_shared);
        write(ready[1], "x", 1);
        for (;;) sleep(1);
    }
    char c;
    read(ready[0], &c, 1);
    pthread_create(&q, 0, quitter, 0);
    pthread_join(q, 0);
    pthread_create(&h, 0, holder, 0);
    pthread_create(&f, 0, fake_waiter, 0);
    pthread_create(&r, 0, raw_waiter, 0);
    pthread_create(&s, 0, shared_waiter, 0);
    pthread_create(&a, 0, array_waiter, 0);
    usleep(200000);
    pthread_mutex_lock(&g_x);
    return 0;
}
"#;

// #830, 3: an owner missing from the target is "not among the target's threads", never
// an exit, and a process-shared mutex says its owner may be another process's thread.
// A word that only looks like an owner field is an `owner_guess`, without an edge; a
// really locked mutex waited on without glibc frames still names its owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_census_owners_are_not_overstated() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-thread-census-owners", "owners", OWNERS_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "owners" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let stop = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    let census = tool(&state, "thread_census", json!({})).await;
    assert_eq!(census["mutex_owner_offset_from"], "dwarf", "{census}");

    let main = census["threads"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["tid"].as_i64() == Some(pid)))
        .unwrap_or_else(|| panic!("main thread: {census}"));
    assert_eq!(main["primitive"], "mutex", "{census}");
    assert!(
        main["on"]
            .as_str()
            .is_some_and(|on| on.starts_with("mutex g_x ")),
        "{census}"
    );
    assert_eq!(main["owner_not_in_target"], true, "{census}");
    assert!(main.get("owner_exited").is_none(), "{census}");
    assert!(main.get("process_shared").is_none(), "{census}");
    assert!(
        text(&main["note"]).contains("not among the target's threads"),
        "{census}"
    );

    let shared = row_in(&census, "shared_waiter");
    assert_eq!(shared["primitive"], "mutex", "{census}");
    assert_eq!(shared["process_shared"], true, "{census}");
    assert_eq!(shared["owner_not_in_target"], true, "{census}");
    assert!(shared.get("owner_exited").is_none(), "{census}");
    assert!(text(&shared["note"]).contains("process-shared"), "{census}");

    let holder = tid_of(row_in(&census, "holder"));
    let fake = row_in(&census, "fake_waiter");
    assert_eq!(fake["primitive"], "futex", "{census}");
    assert!(fake["owner_tid"].is_null(), "{census}");
    assert_eq!(fake["owner_guess"].as_i64(), Some(holder), "{census}");
    let raw = row_in(&census, "raw_waiter");
    assert_eq!(raw["primitive"], "mutex", "{census}");
    assert_eq!(raw["owner_tid"].as_i64(), Some(holder), "{census}");
    assert!(raw.get("owner_guess").is_none(), "{census}");
    // #830: a raw-futex array whose words fit the lock, owner and kind of a mutex, but
    // not its user count, is no mutex.
    let array = row_in(&census, "array_waiter");
    assert_eq!(array["primitive"], "futex", "{census}");
    assert!(array["owner_tid"].is_null(), "{census}");
    assert_eq!(array["owner_guess"].as_i64(), Some(holder), "{census}");
    assert!(text(&array["note"]).contains("__nusers"), "{census}");
    assert_eq!(census["cycles"], json!([]), "{census}");
    tool(&state, "reset", json!({})).await;
}

/// `victim` spins in `interrupted_here` until SIGUSR1's handler `on_usr1` runs on it and
/// blocks in `pthread_mutex_lock` on `g_m`, which `main` holds (#830).
const SIGNAL_FRAME_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

pthread_mutex_t g_m = PTHREAD_MUTEX_INITIALIZER;
volatile unsigned long spun;

static void on_usr1(int s) {
    (void)s;
    pthread_mutex_lock(&g_m);
}

__attribute__((noinline)) void interrupted_here(void) {
    for (;;) spun++;
}

static void *victim(void *x) {
    interrupted_here();
    return x;
}

int main(void) {
    pthread_t v;
    signal(SIGUSR1, on_usr1);
    pthread_mutex_lock(&g_m);
    pthread_create(&v, 0, victim, 0);
    usleep(100000);
    pthread_kill(v, SIGUSR1);
    for (;;) pause();
}
"#;

// #830: the census unwinds through a signal frame as backtrace does: a thread blocked in
// a handler shows the handler, glibc's `__restore_rt` and the code the signal
// interrupted, and its wait still names the mutex and its owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_census_unwinds_through_a_signal_frame() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-thread-census-sigframe",
        "sigframe",
        SIGNAL_FRAME_FIXTURE,
    )
    .await;
    let launched = tool(&state, "launch", json!({ "binary": "sigframe" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "stop": false }),
    )
    .await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    let census = tool(&state, "thread_census", json!({ "frames": 16 })).await;
    let row = row_in(&census, "on_usr1");
    assert_eq!(row["primitive"], "mutex", "{census}");
    assert_eq!(row["owner_tid"].as_i64(), Some(pid), "{census}");
    let frames: Vec<&str> = row["frames"]
        .as_array()
        .expect("frames")
        .iter()
        .map(|f| f.as_str().unwrap_or_default())
        .collect();
    let at = |name: &str| frames.iter().position(|f| f.starts_with(name));
    let (handler, trampoline, interrupted, caller) = (
        at("on_usr1"),
        at("__restore_rt"),
        at("interrupted_here"),
        at("victim"),
    );
    assert!(handler.is_some(), "{frames:?}");
    assert_eq!(trampoline, handler.map(|h| h + 1), "{frames:?}");
    assert_eq!(interrupted, trampoline.map(|t| t + 1), "{frames:?}");
    assert_eq!(caller, interrupted.map(|i| i + 1), "{frames:?}");
    tool(&state, "reset", json!({})).await;
}
