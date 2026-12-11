// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `addr_info` address classification: globals, heap, stacks, TLS.

use super::*;

const ADDR_INFO_FIXTURE: &str = r#"#include <pthread.h>
#include <stdlib.h>
#include <sys/mman.h>
const char *greeting = "addr-info-rodata";
long g_counter;
int *heap_ptr;
void *shared_anon;
__attribute__((noinline)) void park(int *local) {
    *local += 1;
}
void *worker(void *arg) {
    int local = 5;
    park(&local);
    return arg;
}
int main(void) {
    heap_ptr = malloc(64);
    shared_anon = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    pthread_join(t, NULL);
    heap_ptr[0] = (int)g_counter + 1;
    return 0;
}
"#;

async fn addr_info(state: &Arc<Mutex<AppState>>, addr: Value) -> Value {
    tool(state, "addr_info", json!({ "addr": addr })).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addr_info_classifies_globals_heap_stacks_guards_and_null() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-addr-info", "addrinfo", ADDR_INFO_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "addrinfo" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let worker = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(worker, pid, "park runs in the worker: {stop}");

    let global = addr_info(&state, json!("g_counter")).await;
    assert_eq!(global["class"], "module", "{global}");
    assert_eq!(global["section"], ".bss", "{global}");
    assert_eq!(global["symbol"]["symbol"], "g_counter", "{global}");
    assert_eq!(
        text(&global["summary"]),
        "addrinfo .bss g_counter",
        "{global}"
    );
    // B-24 defect 4: a reverse lookup at a global's exact address names it.
    let g_addr = global["addr"].as_u64().unwrap();
    assert_reverse_lookup(&state, g_addr, "g_counter", 0).await;

    let rodata = addr_info(&state, json!(read_u64_at(&state, "greeting").await)).await;
    assert_eq!(rodata["class"], "module", "{rodata}");
    assert_eq!(rodata["section"], ".rodata", "{rodata}");

    let heap_addr = read_u64_at(&state, "heap_ptr").await;
    let heap = addr_info(&state, json!(heap_addr)).await;
    assert_eq!(heap["class"], "heap", "{heap}");
    assert!(text(&heap["summary"]).starts_with("[heap] +0x"), "{heap}");

    // park(int *local): rdi points at the worker's stack local.
    let local = addr_info(&state, json!("$rdi")).await;
    assert_eq!(local["class"], "stack", "{local}");
    assert_eq!(local["thread_stack_of"].as_i64(), Some(worker), "{local}");
    assert!(
        text(&local["summary"]).starts_with(&format!("stack of thread {worker} (sp+0x")),
        "{local}"
    );

    let below = local["region"]["start"].as_u64().unwrap() - 8;
    let guard = addr_info(&state, json!(below)).await;
    assert_eq!(guard["class"], "guard", "{guard}");
    assert_eq!(
        text(&guard["summary"]),
        format!("guard page below thread {worker} stack"),
        "{guard}"
    );

    let shared = addr_info(
        &state,
        json!(read_u64_at(&state, "shared_anon").await + 0x10),
    )
    .await;
    assert_eq!(shared["class"], "shared_anon", "{shared}");
    assert!(
        text(&shared["summary"]).starts_with("shared anon rw-s +0x10"),
        "{shared}"
    );

    let null = addr_info(&state, json!(8)).await;
    assert_eq!(null["class"], "null_page", "{null}");
    assert_eq!(null["summary"], "null page (NULL+0x8)", "{null}");

    // A watch stop on a heap address names its region instead of null.
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": heap_addr, "kind": "watch_write", "len": 4 }),
    )
    .await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "watchpoint", "{hit}");
    assert!(
        text(&hit["stop_reason"]["watch"]["addr_location"]).starts_with("[heap] +0x"),
        "{hit}"
    );
    tool(&state, "stop", json!({})).await;
}

/// Two threads on the middle 256 KiB slices of one mmap with unrelated memory below and
/// above them (one VMA), a third on a 64 KiB malloc'd stack inside [heap], a fourth on a
/// default glibc stack, and a perf map the target wrote with stale entries over an
/// unmapped address and a live heap chunk.
const ADDR_INFO_STACKS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>
#define SLICE (256 * 1024)
#define HEAP_STACK 65536
char *under, *pair;
char *heap_before, *heap_stack, *heap_after;
void *locals[4];
void *selfs[4];
void *main_self;
pthread_barrier_t bar;
__attribute__((noinline)) void ready(void) {}
void *parked(void *arg) {
    volatile int local = 1;
    locals[(long)arg] = (void *)&local;
    selfs[(long)arg] = (void *)pthread_self();
    pthread_barrier_wait(&bar);
    pthread_barrier_wait(&bar);
    return NULL;
}
static void start(pthread_t *t, void *stack, size_t size, long slot) {
    pthread_attr_t a;
    pthread_attr_init(&a);
    pthread_attr_setstack(&a, stack, size);
    pthread_create(t, &a, parked, (void *)slot);
}
int main(void) {
    main_self = (void *)pthread_self();
    heap_before = malloc(64);
    heap_stack = malloc(HEAP_STACK);
    heap_after = malloc(64);
    under = mmap(NULL, 4 * SLICE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    pair = under + SLICE;
    char path[64];
    snprintf(path, sizeof path, "/tmp/perf-%d.map", getpid());
    FILE *f = fopen(path, "w");
    fprintf(f, "100000 1000 stale_unmapped\n%lx 40 stale_heap\n", (unsigned long)heap_before);
    fclose(f);
    pthread_barrier_init(&bar, NULL, 5);
    pthread_t t[4];
    start(&t[0], pair, SLICE, 0);
    start(&t[1], pair + SLICE, SLICE, 1);
    start(&t[2], heap_stack, HEAP_STACK, 2);
    pthread_create(&t[3], NULL, parked, (void *)3);
    pthread_barrier_wait(&bar);
    ready();
    pthread_barrier_wait(&bar);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    unlink(path);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addr_info_bounds_thread_stacks_by_their_tcb_and_ignores_stale_perf_maps() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-addr-info-stacks", "stacks", ADDR_INFO_STACKS_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "stacks" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    // Each half of the shared mapping is its own thread's stack.
    let mut owners = Vec::new();
    for slot in 0..2 {
        let local = read_u64_at(&state, &format!("locals+{}", slot * 8)).await;
        let info = addr_info(&state, json!(local)).await;
        assert_eq!(info["class"], "stack", "slot {slot}: {info}");
        assert!(info.get("ambiguous").is_none(), "slot {slot}: {info}");
        owners.push(info["thread_stack_of"].as_i64().unwrap());
    }
    assert_ne!(owners[0], owners[1]);
    assert!(!owners.contains(&pid), "{owners:?}");

    // The unrelated third above both stacks is plain anonymous memory.
    let pair = read_u64_at(&state, "pair").await;
    let extra = addr_info(&state, json!(pair + 2 * 256 * 1024 + 0x100)).await;
    assert_eq!(extra["class"], "anon", "{extra}");
    assert!(extra["thread_stack_of"].is_null(), "{extra}");

    // #538: so is the unrelated slice merged below them (one slice below the lower TCB).
    let under = addr_info(&state, json!(pair - 256 * 1024 + 0x100)).await;
    assert_eq!(under["class"], "anon", "{under}");
    assert!(under["thread_stack_of"].is_null(), "{under}");
    // The top of the lower slice is that thread's TCB, not the stack of the one above.
    let tcb0 = read_u64_at(&state, "selfs").await;
    assert!(tcb0 > pair && tcb0 < pair + 256 * 1024, "{tcb0:#x}");
    let top = addr_info(&state, json!(pair + 256 * 1024 - 0x10)).await;
    assert_eq!(top["class"], "tcb", "{top}");
    assert_eq!(top["tcb_of"].as_i64(), Some(owners[0]), "{top}");
    assert!(top["thread_stack_of"].is_null(), "{top}");
    let upper = addr_info(&state, json!(pair + 256 * 1024 + 0x100)).await;
    assert_eq!(
        upper["thread_stack_of"].as_i64(),
        Some(owners[1]),
        "{upper}"
    );
    // From fs_base up, at the top of a default stack mapping: that thread's TCB, from
    // its first to its last byte.
    let tcb_size = read_u64_at(&state, "libc.so.6!_thread_db_sizeof_pthread").await & 0xffff_ffff;
    let local = read_u64_at(&state, "locals+24").await;
    let default_owner = addr_info(&state, json!(local)).await["thread_stack_of"].as_i64();
    let tcb3 = read_u64_at(&state, "selfs+24").await;
    for at in [0, 0x10, tcb_size - 1] {
        let tcb = addr_info(&state, json!(tcb3 + at)).await;
        assert_eq!(tcb["class"], "tcb", "{tcb}");
        assert_eq!(tcb["tcb_of"].as_i64(), default_owner, "{tcb}");
        assert_eq!(
            text(&tcb["summary"]),
            format!(
                "TCB of thread {} (fs_base+0x{at:x})",
                default_owner.unwrap()
            ),
            "{tcb}"
        );
    }
    let at_fs_base = addr_info(&state, json!(tcb0)).await;
    assert_eq!(
        at_fs_base["tcb_of"].as_i64(),
        Some(owners[0]),
        "{at_fs_base}"
    );
    // The main thread's sp is in [stack]; its TCB is elsewhere and still named.
    let main_tcb = read_u64_at(&state, "main_self").await;
    for at in [0, 0x10] {
        let tcb = addr_info(&state, json!(main_tcb + at)).await;
        assert_eq!(tcb["tcb_of"].as_i64(), Some(pid), "{tcb}");
        assert!(
            text(&tcb["summary"]).contains(&format!("TCB of thread {pid} (fs_base+0x{at:x})")),
            "{tcb}"
        );
        assert!(tcb["near_thread_stack"].is_null(), "{tcb}");
    }

    // A stack in a malloc'd buffer names its thread; the heap around it does not.
    let local = read_u64_at(&state, "locals+16").await;
    let in_heap = addr_info(&state, json!(local)).await;
    assert_eq!(in_heap["class"], "heap", "{in_heap}");
    let heap_thread = in_heap["thread_stack_of"].as_i64();
    assert!(
        heap_thread.is_some_and(|t| t != pid && !owners.contains(&t)),
        "{in_heap}"
    );
    let after = addr_info(&state, json!(read_u64_at(&state, "heap_after").await)).await;
    let last = in_heap["region"]["end"].as_u64().unwrap() - 1;
    let last = addr_info(&state, json!(last)).await;
    for plain in [&after, &last] {
        assert_eq!(plain["class"], "heap", "{plain}");
        assert!(plain["thread_stack_of"].is_null(), "{plain}");
    }

    // Stale perf map entries never override the memory map.
    let before = addr_info(&state, json!(read_u64_at(&state, "heap_before").await)).await;
    assert_eq!(before["class"], "heap", "{before}");
    assert!(before["thread_stack_of"].is_null(), "{before}");
    assert!(
        text(&before["stale_perf_map"]).contains("stale_heap"),
        "{before}"
    );
    let unmapped = addr_info(&state, json!(0x10_0010)).await;
    assert_eq!(unmapped["class"], "unmapped", "{unmapped}");
    assert!(unmapped["region"].is_null(), "{unmapped}");
    assert!(
        text(&unmapped["stale_perf_map"]).contains("stale_unmapped"),
        "{unmapped}"
    );
    tool(&state, "stop", json!({})).await;
    let _ = std::fs::remove_file(format!("/tmp/perf-{pid}.map"));
}

/// #564: the main thread stores where its `__thread` variable is, then a worker on a
/// default glibc stack installs a sigaltstack and sends itself SIGUSR1, whose handler
/// runs there.
const ADDR_INFO_ALTSTACK_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#define ALT_SIZE (64 * 1024)
__thread int tls_x = 7;
void *main_tls, *worker_tls, *body_local;
char *alt_base;
__attribute__((noinline)) void ready(void) {}
__attribute__((noinline)) void in_handler(void) {}
static void on_usr1(int sig) {
    (void)sig;
    in_handler();
}
void *worker(void *arg) {
    stack_t ss;
    memset(&ss, 0, sizeof ss);
    alt_base = mmap(NULL, ALT_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ss.ss_sp = alt_base;
    ss.ss_size = ALT_SIZE;
    sigaltstack(&ss, NULL);
    volatile int local = 1;
    body_local = (void *)&local;
    worker_tls = (void *)&tls_x;
    pthread_kill(pthread_self(), SIGUSR1);
    return arg;
}
int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sa.sa_flags = SA_ONSTACK;
    sigaction(SIGUSR1, &sa, NULL);
    main_tls = (void *)&tls_x;
    ready();
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    pthread_join(t, NULL);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addr_info_keeps_a_threads_stack_while_it_runs_on_a_sigaltstack() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-addr-info-altstack",
        "altstack",
        ADDR_INFO_ALTSTACK_FIXTURE,
    )
    .await;
    let launched = tool(&state, "launch", json!({ "binary": "altstack" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "in_handler" })).await;
    let signal = cont(&state).await;
    assert_eq!(signal["stop_reason"]["signal"], "SIGUSR1", "{signal}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let worker = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(worker, pid, "{stop}");

    // The handler runs on the sigaltstack: that is the worker's stack for now.
    let alt_base = read_u64_at(&state, "alt_base").await;
    let sp = addr_info(&state, json!("$rsp")).await;
    let region = &sp["region"];
    assert!(
        region["start"].as_u64().unwrap() <= alt_base && alt_base < region["end"].as_u64().unwrap(),
        "{sp}"
    );
    assert_eq!(sp["class"], "stack", "{sp}");
    assert_eq!(sp["thread_stack_of"].as_i64(), Some(worker), "{sp}");
    assert!(
        text(&sp["summary"]).starts_with(&format!("stack of thread {worker} (sp+0x0")),
        "{sp}"
    );

    // The interrupted body's local is still on the worker's regular stack, a guess
    // since its sp is elsewhere.
    let local = addr_info(&state, json!(read_u64_at(&state, "body_local").await)).await;
    assert_eq!(local["class"], "stack", "{local}");
    assert_eq!(local["thread_stack_of"].as_i64(), Some(worker), "{local}");
    assert_eq!(local["ambiguous"], true, "{local}");
    assert!(
        text(&local["summary"]).ends_with("below fs_base, sp off this stack)"),
        "{local}"
    );
    // So is its static TLS, right below its TCB.
    let tls = addr_info(&state, json!(read_u64_at(&state, "worker_tls").await)).await;
    assert_eq!(tls["class"], "tls", "{tls}");
    assert_eq!(tls["tls_of"].as_i64(), Some(worker), "{tls}");
    assert!(tls["thread_stack_of"].is_null(), "{tls}");
    tool(&state, "stop", json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addr_info_names_the_main_threads_static_tls() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-addr-info-main-tls",
        "maintls",
        ADDR_INFO_ALTSTACK_FIXTURE,
    )
    .await;
    let launched = tool(&state, "launch", json!({ "binary": "maintls" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let at = read_u64_at(&state, "main_tls").await;
    let fs_base = tool(&state, "get_regs", json!({})).await["regs"]["fs_base"]
        .as_u64()
        .unwrap();
    assert!(at < fs_base, "{at:#x} {fs_base:#x}");
    let tls = addr_info(&state, json!(at)).await;
    assert_eq!(tls["class"], "tls", "{tls}");
    assert_eq!(tls["tls_of"].as_i64(), Some(pid), "{tls}");
    assert_eq!(
        text(&tls["summary"]),
        format!("static TLS of thread {pid} (fs_base-0x{:x})", fs_base - at),
        "{tls}"
    );
    assert!(tls["near_thread_stack"].is_null(), "{tls}");
    assert!(tls["thread_stack_of"].is_null(), "{tls}");
    // Its TCB is still named from fs_base up.
    let tcb = addr_info(&state, json!(fs_base)).await;
    assert_eq!(tcb["tcb_of"].as_i64(), Some(pid), "{tcb}");
    tool(&state, "stop", json!({})).await;
}

// #564: in a non-PIE static program the main thread's TCB and static TLS sit in the
// brk [heap], below 16 MiB, so unused DTV slots ({0, 0}) are not its lowest block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addr_info_names_static_tls_in_a_static_program() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-addr-info-static-tls");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("statictls.c"),
        "__thread int tls_x = 7;\nvoid *main_tls;\n\
         __attribute__((noinline)) void ready(void) {}\n\
         int main(void) { main_tls = (void *)&tls_x; ready(); return 0; }\n",
    )
    .unwrap();
    let built = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-static", "-no-pie", "-pthread"])
        .args(["-o", "statictls", "statictls.c"])
        .current_dir(&root)
        .output()
        .expect("gcc available (run in the Docker test container)");
    if !built.status.success() {
        eprintln!(
            "skipping: static glibc does not link here: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        return;
    }
    let state = registered_state(&base, &root).await;
    let launched = tool(&state, "launch", json!({ "binary": "statictls" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let at = read_u64_at(&state, "main_tls").await;
    let fs_base = tool(&state, "get_regs", json!({})).await["regs"]["fs_base"]
        .as_u64()
        .unwrap();
    assert!(at < fs_base, "{at:#x} {fs_base:#x}");
    let tls = addr_info(&state, json!(at)).await;
    assert_eq!(tls["class"], "heap", "{tls}");
    assert_eq!(tls["tls_of"].as_i64(), Some(pid), "{tls}");
    assert!(
        text(&tls["summary"]).ends_with(&format!(
            " (static TLS of thread {pid}, fs_base-0x{:x})",
            fs_base - at
        )),
        "{tls}"
    );
    tool(&state, "stop", json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_reads_parameters_and_locals_in_every_frame() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-locals");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "fixture", "cwd": root.display().to_string() }),
    )
    .await;
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("fixture.c:{LEAF_LINE}") }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    // #309: leaf(int *p) in frame 0, middle(int *p) in 1, main's `int x = 41` in 2.
    let var = |out: &Value, name: &str| {
        out["vars"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .unwrap_or_else(|| panic!("no {name}: {out}"))
            .clone()
    };
    let leaf = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(leaf["function"], "leaf", "{leaf}");
    let p = var(&leaf, "p");
    assert_eq!(p["role"], "param");
    assert_eq!(p["type"], "int *");
    assert_eq!(p["kind"], "pointer");
    let x_addr = text(&p["value"]).to_string();
    assert!(
        x_addr.starts_with("0x7f"),
        "p points at main's stack: {leaf}"
    );

    let main = tool(
        &state,
        "frame_locals",
        json!({ "frame": 2, "detail": true }),
    )
    .await;
    assert_eq!(main["function"], "main", "{main}");
    let x = var(&main, "x");
    assert_eq!(x["role"], "local");
    assert_eq!(x["value"], "41", "{main}");
    assert_eq!(text(&x["addr_hex"]), x_addr, "leaf's p is &x in main");

    let middle = tool(&state, "frame_locals", json!({ "frame": 1 })).await;
    assert_eq!(middle["function"], "middle", "{middle}");
    let lines = middle["vars"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "{middle}");
    let line = text(&lines[0]);
    assert!(
        line.starts_with("param p: int * @0x") && line.ends_with(&format!("= {x_addr}")),
        "{middle}"
    );

    // #470: a caller frame's label is the line of the call, as in `backtrace`, not the
    // line of its return address (main's `middle(&x);` is followed by `counter = x;`).
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    for (frame, call_line) in [(1, 7), (2, 11)] {
        let out = tool(&state, "frame_locals", json!({ "frame": frame })).await;
        let label = text(&out["label"]);
        assert_eq!(label, text(&bt["frames"][frame]["label"]), "{out} / {bt}");
        assert!(label.ends_with(&format!("fixture.c:{call_line})")), "{out}");
        assert_eq!(out["call_line"], true, "{out}");
    }
    assert!(leaf.get("call_line").is_none(), "{leaf}");

    // `names` narrows; a frame past the stack is an error, not a guess.
    let none = tool(
        &state,
        "frame_locals",
        json!({ "frame": 2, "names": ["nope"] }),
    )
    .await;
    assert_eq!(none["vars"].as_array().unwrap().len(), 0, "{none}");
    assert_eq!(none["vars_filtered_out"], 5);
    // #478: a name that exists is matched exactly, so `L` is not also `val`, `slot`, `loop`;
    // a name that does not exist still finds every name containing it.
    let names = |out: &Value| -> Vec<String> {
        let vars = out["vars"].as_array().unwrap();
        let names = vars.iter().map(|v| text(&v["name"]).to_string());
        names.collect()
    };
    let exact = tool(
        &state,
        "frame_locals",
        json!({ "frame": 2, "names": ["L"], "detail": true }),
    )
    .await;
    assert_eq!(names(&exact), ["L"], "{exact}");
    assert_eq!(exact["names"], json!([{ "name": "L", "matched": "exact" }]));
    let sub = tool(
        &state,
        "frame_locals",
        json!({ "frame": 2, "names": ["oo"], "detail": true }),
    )
    .await;
    assert_eq!(names(&sub), ["loop"], "{sub}");
    assert_eq!(sub["names"][0]["matched"], "substring", "{sub}");
    let lower = tool(
        &state,
        "frame_locals",
        json!({ "frame": 2, "names": ["l"], "detail": true }),
    )
    .await;
    assert_eq!(
        names(&lower).len(),
        4,
        "no `l`: L, val, slot, loop: {lower}"
    );
    let deep = call_tool("frame_locals", json!({ "frame": 200 }), &state).await;
    assert!(
        deep.unwrap_err().to_string().contains("past the stack"),
        "frame 200"
    );
    let beyond = call_tool("frame_locals", json!({ "frame": 300 }), &state).await;
    assert!(beyond.unwrap_err().to_string().contains("256"), "frame 300");
    // main's caller is libc's start code: its variables come from glibc's debug file
    // (libc6-dbg, #433); without one it is named, with no variables and a note.
    let libc = tool(&state, "frame_locals", json!({ "frame": 3 })).await;
    if libc["vars"].as_array().unwrap().is_empty() {
        assert!(text(&libc["note"]).starts_with("no variables"), "{libc}");
    } else {
        assert_eq!(libc["function"], "__libc_start_call_main", "{libc}");
    }
}

const HEX_FIXTURE: &str = r#"__attribute__((noinline)) long park(long cage) {
    return cage + 1;
}
int main(void) {
    return (int)park(0x206100000000L);
}
"#;

/// #671: `get_regs` has `regs_hex` beside `regs`, and every `maps` row has
/// `start_hex` / `end_hex` beside its numeric bounds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_regs_and_maps_carry_hex_beside_the_numbers() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-regs-maps-hex", "hexregs", HEX_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "hexregs" })).await;
    // #681: launch's initial maps have the maps tool's rows.
    assert_hex_map_rows(&launched);
    tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let got = tool(&state, "get_regs", json!({})).await;
    let regs = got["regs"].as_object().expect("regs");
    let hex = got["regs_hex"].as_object().expect("regs_hex");
    assert_eq!(
        regs.keys().collect::<Vec<_>>(),
        hex.keys().collect::<Vec<_>>(),
        "{got}"
    );
    for (k, v) in regs {
        let n = v.as_u64().unwrap_or_else(|| panic!("{k} numeric: {got}"));
        assert_eq!(hex[k], json!(format!("0x{n:x}")), "{k}: {got}");
    }
    assert_eq!(hex["rdi"], "0x206100000000", "{got}");

    assert_hex_map_rows(&tool(&state, "maps", json!({})).await);
    tool(&state, "stop", json!({})).await;
}

fn assert_hex_map_rows(result: &Value) {
    let rows = result["maps"].as_array().expect("maps");
    assert!(!rows.is_empty(), "{result}");
    for row in rows {
        let (start, end) = (row["start"].as_u64().unwrap(), row["end"].as_u64().unwrap());
        assert!(start < end, "{row}");
        assert_eq!(row["start_hex"], json!(format!("0x{start:x}")), "{row}");
        assert_eq!(row["end_hex"], json!(format!("0x{end:x}")), "{row}");
        assert!(row["perms"].is_string() && row["path"].is_string(), "{row}");
    }
}

/// #681: `set_regs` takes `get_regs`' `regs_hex` back as it is and a negative integer
/// as two's complement; any other value is refused, naming the register, with no
/// register written, even one listed before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_regs_takes_hex_and_negative_values_and_refuses_the_rest_whole() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-set-regs-hex", "setregshex", HEX_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "setregshex" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let regs = || async { tool(&state, "get_regs", json!({})).await };

    let before = regs().await;
    let mut hex = before["regs_hex"].clone();
    hex["rbx"] = json!("0X1234ABCD");
    tool(&state, "set_regs", json!({ "regs": hex })).await;
    let after = regs().await;
    let mut want = before["regs"].clone();
    want["rbx"] = json!(0x1234_abcd);
    assert_eq!(after["regs"], want, "regs_hex round trip: {after}");

    tool(&state, "set_regs", json!({ "regs": { "rax": -1 } })).await;
    let got = regs().await;
    assert_eq!(got["regs"]["rax"], json!(u64::MAX), "{got}");
    assert_eq!(got["regs_hex"]["rax"], "0xffffffffffffffff", "{got}");

    let unchanged = got["regs"].clone();
    let bad = [
        ("rbx", json!("1234")),
        ("rbx", json!(1.5)),
        ("rbx", json!(true)),
        ("rbx", json!(1.8446744073709552e19)),
        ("rbx", json!("0x10000000000000000")),
        ("rsi", json!(null)),
        ("rzz", json!(1)),
    ];
    for (name, v) in bad {
        // rax sorts first, so it is checked before the bad entry.
        let err = refused(
            &state,
            "set_regs",
            json!({ "regs": { "rax": 7, name: v.clone() } }),
        )
        .await;
        assert!(err.contains(name), "{name}={v}: {err}");
        let now = regs().await;
        assert_eq!(now["regs"], unchanged, "{name}={v} wrote registers: {now}");
    }
    tool(&state, "stop", json!({})).await;
}
