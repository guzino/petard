// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `heap_chunk` / `heap_bins` (#497): glibc ptmalloc chunks and free lists, read-only.

use super::*;

/// Main frees three 0x50 chunks (tcache), nine 0x30 chunks (seven fill the tcache, two
/// go to the fastbin) and a 0x510 chunk (unsorted), then frees `twice` twice with the
/// tcache key wiped in between: a tcache[0x70] cycle. `worker` (its own arena and
/// tcache) frees three 0x90 chunks and parks. At `checkpoint` all of that is live; then
/// `victim` overflows into `over`'s size field and `corrupted` stops there.
const HEAP_FIXTURE: &str = r#"#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

void *tc[3];
void *fast[9];
void *live;
void *big;
void *guard;
void *twice;
void *wfreed[3];
void *victim;
void *over;
pthread_barrier_t ready;
pthread_barrier_t done;

__attribute__((noinline)) void checkpoint(void) { __asm__ volatile(""); }
__attribute__((noinline)) void corrupted(void) { __asm__ volatile(""); }

static void *worker(void *x) {
    for (int i = 0; i < 3; i++) wfreed[i] = malloc(0x88);
    for (int i = 0; i < 3; i++) free(wfreed[i]);
    pthread_barrier_wait(&ready);
    pthread_barrier_wait(&done);
    return x;
}

int main(void) {
    pthread_t w;
    pthread_barrier_init(&ready, 0, 2);
    pthread_barrier_init(&done, 0, 2);
    pthread_create(&w, 0, worker, 0);
    pthread_barrier_wait(&ready);
    for (int i = 0; i < 3; i++) tc[i] = malloc(0x48);
    for (int i = 0; i < 9; i++) fast[i] = malloc(0x28);
    live = malloc(0x48);
    big = malloc(0x500);
    guard = malloc(0x18);
    twice = malloc(0x68);
    for (int i = 0; i < 3; i++) free(tc[i]);
    for (int i = 0; i < 9; i++) free(fast[i]);
    free(big);
    free(twice);
    ((void **)twice)[1] = 0; /* wipe the tcache key: glibc no longer sees the double free */
    free(twice);
    checkpoint();
    victim = malloc(0x18);
    over = malloc(0x18);
    memset(victim, 'A', 0x20); /* 8 bytes past the end: over's size field */
    corrupted();
    _exit(0);
}
"#;

async fn ptr_at(state: &Arc<Mutex<AppState>>, pid: i64, sym: &str, index: u64) -> u64 {
    let base = symbol_addr(state, sym).await;
    let bytes = raw_target_bytes(pid, base + 8 * index, 8).expect("read pointer");
    u64::from_le_bytes(bytes.try_into().unwrap())
}

async fn chunk(state: &Arc<Mutex<AppState>>, addr: u64) -> Value {
    tool(state, "heap_chunk", json!({ "addr": addr })).await
}

fn hex(v: u64) -> String {
    format!("0x{v:x}")
}

fn bin<'a>(list: &'a Value, name: &str) -> &'a Value {
    list.as_array()
        .and_then(|bins| bins.iter().find(|b| b["bin"] == name))
        .unwrap_or_else(|| panic!("no {name} in {list}"))
}

// #497: tcache, fastbin and unsorted membership with positions, an in-use chunk, the
// tcache double-free cycle, a second thread's own arena and tcache, and an overflowed
// size field reported as corrupt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_reports_tcache_and_bins_on_glibc_236() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-glibc", "heapfix", HEAP_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "heapfix" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    // tcache[0x50]: freed tc0, tc1, tc2, so tc2 is the head and tc0 the third.
    let tc0 = ptr_at(&state, pid, "tc", 0).await;
    let c = chunk(&state, tc0 + 8).await;
    assert_eq!(
        c["glibc"].as_str().map(|v| v.starts_with("2.")),
        Some(true),
        "{c}"
    );
    assert_eq!(c["state"], "freed", "{c}");
    assert_eq!(c["bin"], "tcache[0x50]", "{c}");
    assert_eq!(c["position"], 2, "{c}");
    assert_eq!(c["thread"].as_i64(), Some(pid), "{c}");
    assert_eq!(c["chunk"], hex(tc0 - 16), "{c}");
    assert_eq!(c["size"], "0x50", "{c}");
    assert_eq!(c["offset_in_user"], "+0x8", "{c}");
    assert!(text(&c["note"]).contains("tcache key"), "{c}");
    let tc2 = ptr_at(&state, pid, "tc", 2).await;
    let head = chunk(&state, tc2).await;
    assert_eq!(head["position"], 0, "{head}");
    // Safe-linking decoded: the head's next is tc1's user pointer.
    let tc1 = ptr_at(&state, pid, "tc", 1).await;
    assert_eq!(head["fd"], hex(tc1), "{head}");

    // 0x30: the first seven frees fill the tcache, the last two are fastbin chunks.
    let f0 = chunk(&state, ptr_at(&state, pid, "fast", 0).await).await;
    assert_eq!(f0["bin"], "tcache[0x30]", "{f0}");
    let f8 = chunk(&state, ptr_at(&state, pid, "fast", 8).await).await;
    assert_eq!(
        (f8["state"].clone(), f8["bin"].clone()),
        (json!("freed"), json!("fastbin[0x30]")),
        "{f8}"
    );
    assert_eq!(f8["position"], 0, "{f8}");
    let f7 = chunk(&state, ptr_at(&state, pid, "fast", 7).await).await;
    assert_eq!(f7["bin"], "fastbin[0x30]", "{f7}");
    assert_eq!(f7["position"], 1, "{f7}");

    // Above the tcache range: the unsorted bin.
    let big = ptr_at(&state, pid, "big", 0).await;
    let b = chunk(&state, big).await;
    assert_eq!(
        (b["bin"].clone(), b["size"].clone()),
        (json!("unsorted"), json!("0x510")),
        "{b}"
    );
    let live = chunk(&state, ptr_at(&state, pid, "live", 0).await).await;
    assert_eq!(live["state"], "in_use", "{live}");
    assert!(live["bin"].is_null(), "{live}");

    // The double free: one chunk twice on tcache[0x70], a cycle.
    let dup = ptr_at(&state, pid, "twice", 0).await;
    let d = chunk(&state, dup).await;
    assert_eq!(d["bin"], "tcache[0x70]", "{d}");
    assert!(text(&d["note"]).contains("double free"), "{d}");

    // The worker's chunks: its own arena (NON_MAIN_ARENA) and its own tcache.
    let wf = ptr_at(&state, pid, "wfreed", 0).await;
    let w = chunk(&state, wf).await;
    assert_eq!(w["bin"], "tcache[0x90]", "{w}");
    let wtid = w["thread"].as_i64().expect("worker tid");
    assert_ne!(wtid, pid, "{w}");
    assert!(
        w["flags"]
            .as_array()
            .unwrap()
            .contains(&json!("NON_MAIN_ARENA")),
        "{w}"
    );
    assert_eq!(w["heap"]["main"], false, "{w}");

    let bins = tool(&state, "heap_bins", json!({})).await;
    let threads = bins["tcache"].as_array().unwrap();
    let main_t = threads
        .iter()
        .find(|t| t["tid"].as_i64() == Some(pid))
        .expect("main tcache");
    let work_t = threads
        .iter()
        .find(|t| t["tid"].as_i64() == Some(wtid))
        .expect("worker tcache");
    assert_ne!(main_t["tcache"], work_t["tcache"], "{bins}");
    assert_ne!(main_t["arena"], work_t["arena"], "{bins}");
    let cyc = bin(&main_t["bins"], "tcache[0x70]");
    assert_eq!(cyc["cycle"], true, "{cyc}");
    assert_eq!(cyc["cycle_at"], hex(dup - 16), "{cyc}");
    assert_eq!(cyc["count"], 2, "{cyc}");
    assert_eq!(cyc["length"], 1, "{cyc}");
    let t50 = bin(&main_t["bins"], "tcache[0x50]");
    assert_eq!(
        (t50["count"].clone(), t50["length"].clone()),
        (json!(3), json!(3)),
        "{t50}"
    );
    assert_eq!(t50["chunks"][0], hex(tc2 - 16), "{t50}");
    assert_eq!(bin(&main_t["bins"], "tcache[0x30]")["count"], 7, "{bins}");
    assert_eq!(bin(&work_t["bins"], "tcache[0x90]")["length"], 3, "{bins}");
    let arenas = bins["arenas"].as_array().unwrap();
    assert!(arenas.len() >= 2, "{bins}");
    let main_a = arenas
        .iter()
        .find(|a| a["main"] == true)
        .expect("main arena");
    assert_eq!(
        bin(&main_a["fastbins"], "fastbin[0x30]")["length"],
        2,
        "{bins}"
    );
    assert_eq!(main_a["unsorted"]["chunks"][0], hex(big - 16), "{bins}");
    assert!(
        matches!(text(&bins["main_arena_from"]), "symbol" | "scan"),
        "{bins}"
    );
    let only = tool(
        &state,
        "heap_bins",
        json!({ "thread": wtid, "max_chunks": 1 }),
    )
    .await;
    let only_t = only["tcache"].as_array().unwrap();
    assert_eq!(only_t.len(), 1, "{only}");
    assert_eq!(
        bin(&only_t[0]["bins"], "tcache[0x90]")["chunks"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{only}"
    );
    let err = call_tool("heap_bins", json!({ "thread": 999_999_999 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a thread of the target"), "{err}");

    // The overflow: over's size is 'AAAAAAAA', the walk stops there.
    tool(&state, "set_breakpoint", json!({ "addr": "corrupted" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let victim = ptr_at(&state, pid, "victim", 0).await;
    let over = ptr_at(&state, pid, "over", 0).await;
    let bad = chunk(&state, over).await;
    assert_eq!(bad["state"], "corrupt", "{bad}");
    assert_eq!(bad["corrupt_at"], hex(over - 16), "{bad}");
    assert_eq!(bad["size_field"], "0x4141414141414141", "{bad}");
    assert_eq!(bad["previous_chunk"], hex(victim - 16), "{bad}");
    // Chunks before the corruption still decode.
    assert_eq!(chunk(&state, victim).await["state"], "in_use");
    tool(&state, "stop", json!({})).await;
}

// #497: a static program maps no libc.so.6; the tools refuse it instead of guessing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_tools_refuse_a_static_binary() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-heap-static");
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("heapstatic.c"),
        "#include <stdlib.h>\nvoid *p;\n\
         __attribute__((noinline)) void ready(void) {}\n\
         int main(void) { p = malloc(0x40); free(malloc(0x40)); ready(); return 0; }\n",
    )
    .unwrap();
    let built = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-static", "-o", "heapstatic", "heapstatic.c"])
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
    let launched = tool(&state, "launch", json!({ "binary": "heapstatic" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let p = ptr_at(&state, pid, "p", 0).await;
    for (name, args) in [
        ("heap_chunk", json!({ "addr": p })),
        ("heap_bins", json!({})),
    ] {
        let err = call_tool(name, args, &state).await.unwrap_err().to_string();
        assert!(
            err.contains("no glibc (libc.so.6) is mapped"),
            "{name}: {err}"
        );
    }
    tool(&state, "stop", json!({})).await;
}

/// #836 fixture, one mode per run (`argv[1]`). Every mode first records `arena_truth`,
/// the main arena: a 0x500 chunk freed into the unsorted bin has `fd` =
/// `bin_at(main_arena, 1)`, 96 bytes in; the chunk is then taken back.
/// - `shift`: ten 0x80 chunks freed (seven to the tcache, three to the fastbin) and a
///   0x510 chunk sorted into a largebin.
/// - `many`: 71 chunks of distinct sizes freed into 71 small and large bins (run with
///   no tcache), then sorted.
/// - `mmap`: three mmapped chunks (one merged mapping) and a memalign'ed one.
/// - `tls`: 16 KiB of executable TLS and an executable `__thread` pointer to a zeroed
///   0x290-byte object, in the main thread and in `worker` (its own arena), each with a
///   chunk freed to its tcache.
/// - `big`: 150000 chunks of 0x3f0 bytes (a heap of ~150 MB).
const HEAP_836_FIXTURE: &str = r#"#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

__thread char bigtls[16384];
__thread void *tls_obj;
unsigned long arena_truth;
void *fast[10];
void *big;
void *many[71];
void *m1, *m2, *m3, *mpm;
void *mainfreed, *workfreed, *worktls;
void *last;
pthread_barrier_t ready, done;

__attribute__((noinline)) void checkpoint(void) { __asm__ volatile(""); }

static void truth(void) {
    void *p = malloc(0x4f8);
    void *g = malloc(0x18);
    free(p);
    arena_truth = *(unsigned long *)p - 96;
    p = malloc(0x4f8);
    (void)g;
}

static void *worker(void *x) {
    bigtls[0] = 2;
    tls_obj = calloc(1, 0x288);
    worktls = tls_obj;
    workfreed = malloc(0x58);
    free(workfreed);
    pthread_barrier_wait(&ready);
    pthread_barrier_wait(&done);
    return x;
}

int main(int argc, char **argv) {
    const char *m = argc > 1 ? argv[1] : "";
    pthread_t w;
    truth();
    if (!strcmp(m, "shift")) {
        for (int i = 0; i < 10; i++) fast[i] = malloc(0x78);
        big = malloc(0x500);
        malloc(0x18);
        free(big);
        malloc(0x600); /* sorts big into a largebin (before the fastbins fill: a large
                          request would consolidate them) */
        for (int i = 0; i < 10; i++) free(fast[i]);
    } else if (!strcmp(m, "many")) {
        for (int k = 0; k < 71; k++) {
            size_t size = k < 55 ? 0x90 + 0x10 * k : 0x400 + 0x40 * (k - 55);
            many[k] = malloc(size - 8);
            malloc(0x18);
        }
        for (int k = 0; k < 71; k++) free(many[k]);
        malloc(0x10000);
    } else if (!strcmp(m, "mmap")) {
        m1 = malloc(0x30000);
        m2 = malloc(0x30000);
        m3 = malloc(0x49000);
        posix_memalign(&mpm, 65536, 300000);
    } else if (!strcmp(m, "tls")) {
        bigtls[0] = 1;
        tls_obj = calloc(1, 0x288);
        pthread_barrier_init(&ready, 0, 2);
        pthread_barrier_init(&done, 0, 2);
        pthread_create(&w, 0, worker, 0);
        pthread_barrier_wait(&ready);
        mainfreed = malloc(0x38);
        free(mainfreed);
    } else if (!strcmp(m, "big")) {
        for (int i = 0; i < 150000; i++) last = malloc(0x3e8);
    }
    checkpoint();
    if (!strcmp(m, "tls")) {
        pthread_barrier_wait(&done);
        pthread_join(w, 0);
    }
    _exit(0);
}
"#;

/// Launch the #836 fixture in `mode` (with `env`) and stop at `checkpoint`: its pid.
async fn at_836(state: &Arc<Mutex<AppState>>, mode: &str, env: Value) -> i64 {
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "heap836", "args": [mode], "env": env }),
    )
    .await;
    tool(state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{mode}: {stop}");
    launched["pid"].as_i64().unwrap()
}

// #836: with three 0x80 fastbin chunks and a largebin chunk, the malloc_state read 0x20
// bytes early passes the bin checks; the scan must still take the real main arena, so
// bins are named right and arenas counted right.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_main_arena_scan_is_not_fooled_by_a_shifted_copy() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-836-shift", "heap836", HEAP_836_FIXTURE).await;
    let pid = at_836(&state, "shift", json!({})).await;
    let truth = ptr_at(&state, pid, "arena_truth", 0).await;
    let bins = tool(&state, "heap_bins", json!({})).await;
    assert_eq!(bins["main_arena"], hex(truth), "{bins}");
    assert_eq!(bins["arenas"].as_array().map(Vec::len), Some(1), "{bins}");
    let f9 = chunk(&state, ptr_at(&state, pid, "fast", 9).await).await;
    assert_eq!(f9["bin"], "fastbin[0x80]", "{f9}");
    let b = chunk(&state, ptr_at(&state, pid, "big", 0).await).await;
    assert_eq!(b["state"], "freed", "{b}");
    assert!(text(&b["bin"]).starts_with("largebin["), "{b}");
    tool(&state, "stop", json!({})).await;
}

// #836: 71 of the 127 bins in use (no tcache) is no reason to reject main_arena.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_main_arena_found_with_most_bins_in_use() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-836-many", "heap836", HEAP_836_FIXTURE).await;
    let env = json!({ "GLIBC_TUNABLES": "glibc.malloc.tcache_count=0" });
    let pid = at_836(&state, "many", env).await;
    let truth = ptr_at(&state, pid, "arena_truth", 0).await;
    let bins = tool(&state, "heap_bins", json!({})).await;
    assert_eq!(bins["main_arena"], hex(truth), "{bins}");
    let arena = &bins["arenas"][0];
    let used = arena["smallbins"].as_array().map_or(0, Vec::len)
        + arena["largebins"].as_array().map_or(0, Vec::len);
    assert!(used >= 64, "{used} bins in use: {arena}");
    let first = chunk(&state, ptr_at(&state, pid, "many", 0).await).await;
    assert_eq!(first["bin"], "smallbin[0x90]", "{first}");
    tool(&state, "stop", json!({})).await;
}

// #836: adjacent mmapped chunks merge into one mapping: each address is placed by its
// own chunk's header, a memalign'ed one by the header memalign wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_places_mmapped_chunks_in_a_merged_mapping() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-836-mmap", "heap836", HEAP_836_FIXTURE).await;
    let pid = at_836(&state, "mmap", json!({})).await;
    for name in ["m1", "m2", "m3", "mpm"] {
        let p = ptr_at(&state, pid, name, 0).await;
        let sf = u64::from_le_bytes(
            raw_target_bytes(pid, p - 8, 8)
                .expect("size field")
                .try_into()
                .unwrap(),
        );
        assert_eq!(sf & 2, 2, "{name} is mmapped");
        for addr in [p, p + 0x40, p + 0x2_0000] {
            let c = chunk(&state, addr).await;
            assert_eq!(c["state"], "mmapped", "{name} +0x{:x}: {c}", addr - p);
            assert_eq!(c["chunk"], hex(p - 16), "{name} +0x{:x}: {c}", addr - p);
            assert_eq!(c["size"], hex(sf & !7), "{name} +0x{:x}: {c}", addr - p);
        }
    }
    tool(&state, "stop", json!({})).await;
}

// #836: with 16 KiB of executable TLS and an executable `__thread` pointer to a zeroed
// 0x290-byte object, each thread's tcache is still libc's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_tcache_is_found_past_executable_tls() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-836-tls", "heap836", HEAP_836_FIXTURE).await;
    let pid = at_836(&state, "tls", json!({})).await;
    let bins = tool(&state, "heap_bins", json!({})).await;
    let rows = bins["tcache"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 2, "{bins}");
    let worktls = ptr_at(&state, pid, "worktls", 0).await;
    for row in &rows {
        assert!(!row["tcache"].is_null(), "{row}");
        assert_ne!(row["tcache"], hex(worktls - 16), "{row}");
    }
    let main = chunk(&state, ptr_at(&state, pid, "mainfreed", 0).await).await;
    assert_eq!(
        (main["bin"].clone(), main["thread"].as_i64()),
        (json!("tcache[0x40]"), Some(pid)),
        "{main}"
    );
    let work = chunk(&state, ptr_at(&state, pid, "workfreed", 0).await).await;
    assert_eq!(work["bin"], "tcache[0x60]", "{work}");
    assert!(work["thread"].as_i64().is_some_and(|t| t != pid), "{work}");
    tool(&state, "stop", json!({})).await;
}

/// This process's peak resident set (`VmHWM`), in KiB.
fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0)
}

// #836: a heap_chunk at the end of a ~150 MB heap walks every chunk; the control
// process's memory stays bounded (it cached every page read before).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_on_a_large_heap_keeps_memory_bounded() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-836-big", "heap836", HEAP_836_FIXTURE).await;
    let pid = at_836(&state, "big", json!({})).await;
    let last = ptr_at(&state, pid, "last", 0).await;
    // Reset the peak to the current RSS, then measure the call alone.
    std::fs::write("/proc/self/clear_refs", "5").expect("reset VmHWM");
    let before = peak_rss_kib();
    let c = chunk(&state, last).await;
    let grew = peak_rss_kib().saturating_sub(before);
    assert_eq!(c["state"], "in_use", "{c}");
    assert_eq!(c["chunk"], hex(last - 16), "{c}");
    assert!(
        grew < 48 * 1024,
        "peak RSS grew {grew} KiB for one heap_chunk"
    );
    tool(&state, "stop", json!({})).await;
}

/// #846: `truth()` as in the #836 fixture, one chunk (`before`) and the break
/// (`old_brk`), then by mode:
/// - `blocked`: a read-only page mapped right at the break, so brk cannot grow and glibc
///   mmaps a stretch for the main arena, moving top there.
/// - `sbrk`: the program's own `sbrk(0x3000)` (`foreign`), filled with 'Z'.
/// - `sbrk31`: the program's own `sbrk` of 4 MiB, filled with words of 0x31 (sizes of a
///   chunk) but for its last 0x100 bytes (#900).
/// - `ov11`, `ov1`, `ov10`, `ovpair`: no more mallocs; a one-word overflow out of `a`
///   (the first of `a`, `b`, `c`, `d`, each `malloc(0x28)`) writes a fencepost's size
///   (0x11, 0x1, 0x10) into `b`'s header, `ovpair` 0x10 there and 0x11 into `c`'s (#900).
/// - `prez:N`, `pre31:N`: before any malloc (before `truth()`), the program's own
///   `sbrk(N)` (`foreign`, the start of `[heap]`), zero or filled with words of 0x31;
///   the main arena starts past it (#916).
/// - `forgemid`, `forgetop`: no more mallocs; the main arena's `system_mem` is overwritten
///   to name `c`'s chunk, or `top`, as the first chunk (#925).
/// - `stale17`: no more mallocs; a 0x3000-byte buffer of words of 17 (`foreign`) freed to
///   the unsorted bin (#925).
/// - `oldtop`, `oldtopbig`: as `sbrk`, then the free old top (`oldtop`, found from the
///   first fencepost's `prev_size`) gets the size 0x4141, or one running exactly to the
///   next run's first chunk (`after - 16`) over the fenceposts and the foreign memory
///   (#916).
///
/// Then 0x1000-byte chunks until one lands past the old break (`after`, the first of
/// the new run, followed by top) and a small one (`after2`, which may be carved from the
/// old top glibc freed).
const HEAP_846_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

unsigned long arena_truth;
void *before, *after, *after2, *old_brk, *foreign, *blocker, *a, *b, *c, *d, *oldtop;
unsigned long foreign_len;

__attribute__((noinline)) void checkpoint(void) { __asm__ volatile(""); }

static void truth(void) {
    void *p = malloc(0x4f8);
    void *g = malloc(0x18);
    free(p);
    arena_truth = *(unsigned long *)p - 96;
    p = malloc(0x4f8);
    (void)g;
}

int main(int argc, char **argv) {
    const char *m = argc > 1 ? argv[1] : "";
    if (!strncmp(m, "pre", 3)) {
        foreign_len = strtoul(strchr(m, ':') + 1, 0, 0);
        foreign = sbrk(foreign_len);
        if (m[3] == '3') {
            unsigned long *w = foreign;
            for (size_t i = 0; i < foreign_len / 8; i++) w[i] = 0x31;
        }
    }
    truth();
    before = malloc(0x100);
    a = malloc(0x28); b = malloc(0x28); c = malloc(0x28); d = malloc(0x28);
    if (!strncmp(m, "forge", 5)) {
        unsigned long top = ((unsigned long *)arena_truth)[12];
        unsigned long end = top + (((unsigned long *)top)[1] & ~7ul);
        unsigned long *sm = (unsigned long *)(arena_truth + 2184);
        *sm = end - (!strcmp(m, "forgemid") ? (unsigned long)c - 16 : top);
        checkpoint();
        _exit(0);
    }
    if (!strcmp(m, "stale17")) {
        unsigned long *w = malloc(0x3000);
        for (int i = 0; i < 0x3000 / 8; i++) w[i] = 17;
        void *g = malloc(0x18);
        (void)g;
        free(w);
        foreign = w;
        checkpoint();
        _exit(0);
    }
    if (!strncmp(m, "ov", 2)) {
        unsigned long *bh = (unsigned long *)b - 1, *ch = (unsigned long *)c - 1;
        if (!strcmp(m, "ov11")) *bh = 0x11;
        else if (!strcmp(m, "ov1")) *bh = 0x1;
        else if (!strcmp(m, "ov10")) *bh = 0x10;
        else if (!strcmp(m, "ovpair")) { *bh = 0x10; *ch = 0x11; }
        checkpoint();
        _exit(0);
    }
    old_brk = sbrk(0);
    if (!strcmp(m, "blocked")) {
        uintptr_t pg = ((uintptr_t)old_brk + 0xfff) & ~(uintptr_t)0xfff;
        blocker = mmap((void *)pg, 0x1000, PROT_READ,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
        if (blocker == MAP_FAILED) _exit(3);
    } else if (!strcmp(m, "sbrk") || !strncmp(m, "oldtop", 6)) {
        foreign = sbrk(0x3000);
        memset(foreign, 'Z', 0x3000);
    } else if (!strcmp(m, "sbrk31")) {
        size_t n = 4 << 20;
        foreign = sbrk(n);
        unsigned long *w = foreign;
        for (size_t i = 0; i < n / 8; i++) w[i] = i < n / 8 - 32 ? 0x31 : 0;
    }
    for (;;) {
        void *p = malloc(0x1000);
        if ((uintptr_t)p > (uintptr_t)old_brk) {
            after = p;
            break;
        }
    }
    after2 = malloc(0x100);
    if (!strncmp(m, "oldtop", 6)) {
        unsigned long *f = (unsigned long *)((char *)old_brk - 0x20);
        if (f[1] != 0x10) _exit(4);
        oldtop = (char *)f - f[0];
        ((unsigned long *)oldtop)[1] = !strcmp(m, "oldtop")
            ? 0x4141
            : (unsigned long)((char *)after - 16 - (char *)oldtop) | 1;
    }
    checkpoint();
    _exit(0);
}
"#;

/// Launch the #846 fixture in `mode` and stop at `checkpoint`: its pid.
async fn at_846(state: &Arc<Mutex<AppState>>, mode: &str) -> i64 {
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "heap846", "args": [mode] }),
    )
    .await;
    tool(state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{mode}: {stop}");
    launched["pid"].as_i64().unwrap()
}

/// #846: `main_arena` from libc's symbols and from the scan, each on its own, against
/// the fixture's `truth`. The scan must find it; the symbol, when libc's symbols are
/// loaded, must agree. Returns the symbol's answer.
async fn arena_sources_agree(state: &Arc<Mutex<AppState>>, truth: u64) -> Option<u64> {
    let (symbol, scan) = state
        .lock()
        .await
        .session
        .heap_main_arena_sources()
        .expect("main_arena sources");
    assert_eq!(scan.map(hex), Some(hex(truth)), "main_arena by scan");
    if let Some(s) = symbol {
        assert_eq!(hex(s), hex(truth), "main_arena by symbol");
    }
    symbol
}

fn word(pid: i64, addr: u64) -> u64 {
    u64::from_le_bytes(
        raw_target_bytes(pid, addr, 8)
            .expect("target word")
            .try_into()
            .unwrap(),
    )
}

// #846: brk cannot grow (a mapping right past [heap]), so the main arena goes on in a
// stretch glibc mmaps: main_arena is still found, by symbol and by scan, and the chunks
// and top there are the main arena's, not "not_heap". The old top in [heap] ends with
// two fenceposts, reported as such.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_main_arena_found_when_brk_cannot_grow() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-846-blocked", "heap846", HEAP_846_FIXTURE).await;
    let pid = at_846(&state, "blocked").await;
    let truth = ptr_at(&state, pid, "arena_truth", 0).await;
    let bins = tool(&state, "heap_bins", json!({})).await;
    assert_eq!(bins["main_arena"], hex(truth), "{bins}");
    assert!(bins["note"].is_null(), "{bins}");
    arena_sources_agree(&state, truth).await;
    let after = ptr_at(&state, pid, "after", 0).await;
    let after2 = ptr_at(&state, pid, "after2", 0).await;
    for p in [after, after2] {
        let c = chunk(&state, p).await;
        assert_eq!(c["state"], "in_use", "{c}");
        assert_eq!(c["chunk"], hex(p - 16), "{c}");
        assert_eq!(c["heap"]["main"], true, "{c}");
        assert_eq!(c["heap"]["arena"], hex(truth), "{c}");
    }
    let top = chunk(&state, after + 0x1800).await;
    assert_eq!(top["state"], "top", "{top}");
    assert_eq!(top["heap"]["main"], true, "{top}");
    let before = chunk(&state, ptr_at(&state, pid, "before", 0).await).await;
    assert_eq!(before["state"], "in_use", "{before}");
    let old_brk = ptr_at(&state, pid, "old_brk", 0).await;
    assert_eq!(word(pid, old_brk - 8), 0x11, "the second fencepost");
    let fp = chunk(&state, old_brk - 0x10).await;
    assert_eq!(fp["state"], "fencepost", "{fp}");
    assert_eq!(fp["chunk"], hex(old_brk - 0x10), "{fp}");
    tool(&state, "stop", json!({})).await;
}

// #846: the program's own sbrk between mallocs: glibc cuts the old top with two
// fenceposts and starts the next run past the foreign memory. Chunks past it are
// in_use, not corrupt; the foreign memory is a gap and the fenceposts are fenceposts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_walks_past_a_foreign_sbrk() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-846-sbrk", "heap846", HEAP_846_FIXTURE).await;
    let pid = at_846(&state, "sbrk").await;
    let truth = ptr_at(&state, pid, "arena_truth", 0).await;
    let foreign = ptr_at(&state, pid, "foreign", 0).await;
    let old_brk = ptr_at(&state, pid, "old_brk", 0).await;
    assert_eq!(foreign, old_brk);
    let after = ptr_at(&state, pid, "after", 0).await;
    let after2 = ptr_at(&state, pid, "after2", 0).await;
    for p in [after, after2] {
        let c = chunk(&state, p).await;
        assert_eq!(c["state"], "in_use", "{c}");
        assert_eq!(c["chunk"], hex(p - 16), "{c}");
    }
    assert_eq!(chunk(&state, after + 0x1800).await["state"], "top");
    let gap = chunk(&state, foreign + 0x100).await;
    assert_eq!(gap["state"], "gap", "{gap}");
    assert_eq!(gap["gap_start"], hex(foreign), "{gap}");
    assert_eq!(gap["gap_end"], hex(after - 16), "{gap}");
    let fp = chunk(&state, old_brk - 0x20).await;
    assert_eq!(fp["state"], "fencepost", "{fp}");
    let before = chunk(&state, ptr_at(&state, pid, "before", 0).await).await;
    assert_eq!(before["state"], "in_use", "{before}");
    let bins = tool(&state, "heap_bins", json!({})).await;
    assert_eq!(bins["main_arena"], hex(truth), "{bins}");
    arena_sources_agree(&state, truth).await;
    tool(&state, "stop", json!({})).await;
}

// #900: a one-word overflow writing a fencepost's size into the next chunk's header
// (0x11, 0x1, 0x10, or 0x10 there and 0x11 into the one after) is corrupt, with the
// overflowing chunk named: never a fencepost or a gap that hides the chunks past it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_reports_fencepost_sized_overflows_as_corrupt() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-900-ov", "heap846", HEAP_846_FIXTURE).await;
    for (mode, written) in [
        ("ov11", 0x11),
        ("ov1", 0x1),
        ("ov10", 0x10),
        ("ovpair", 0x10),
    ] {
        let pid = at_846(&state, mode).await;
        let a = ptr_at(&state, pid, "a", 0).await;
        let b = ptr_at(&state, pid, "b", 0).await;
        assert_eq!(word(pid, b - 8), written, "{mode}");
        for s in ["b", "c", "d"] {
            let p = ptr_at(&state, pid, s, 0).await;
            let r = chunk(&state, p).await;
            assert_eq!(r["state"], "corrupt", "{mode} {s}: {r}");
            assert_eq!(r["corrupt_at"], hex(b - 16), "{mode} {s}: {r}");
            assert_eq!(r["size_field"], hex(written), "{mode} {s}: {r}");
            assert_eq!(r["previous_chunk"], hex(a - 16), "{mode} {s}: {r}");
        }
        tool(&state, "stop", json!({})).await;
    }
}

// #900: a foreign sbrk of 4 MiB filled with words that read as chunk sizes made one
// heap_chunk try every 16-byte offset past the fenceposts and walk each one to the end
// (minutes). The search walks each header about once now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_past_a_large_foreign_sbrk_is_quick() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-900-sbrk", "heap846", HEAP_846_FIXTURE).await;
    let pid = at_846(&state, "sbrk31").await;
    let foreign = ptr_at(&state, pid, "foreign", 0).await;
    let after = ptr_at(&state, pid, "after", 0).await;
    assert_eq!(
        after - 16,
        foreign + (4 << 20),
        "the next run starts past the sbrk"
    );
    // The same call before the fenceposts (no search) first: the first heap_chunk of a
    // stop finds the arenas, and this gives the scale.
    let before = ptr_at(&state, pid, "before", 0).await;
    let t = std::time::Instant::now();
    assert_eq!(chunk(&state, before).await["state"], "in_use");
    let plain = t.elapsed();
    let t = std::time::Instant::now();
    let c = chunk(&state, after).await;
    let found = t.elapsed();
    assert_eq!(c["state"], "in_use", "{c}");
    assert_eq!(c["chunk"], hex(after - 16), "{c}");
    let t = std::time::Instant::now();
    let gap = chunk(&state, foreign + 0x100).await;
    let in_gap = t.elapsed();
    assert_eq!(gap["state"], "gap", "{gap}");
    assert_eq!(gap["gap_start"], hex(foreign), "{gap}");
    assert_eq!(gap["gap_end"], hex(after - 16), "{gap}");
    eprintln!(
        "#900 heap_chunk past a 4 MiB foreign sbrk: {found:?} (chunk), {in_gap:?} (gap), {plain:?} (a chunk before it)"
    );
    for took in [found, in_gap] {
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    }
    tool(&state, "stop", json!({})).await;
}

// #846: the libc-symbol path for main_arena. With glibc's debug file (libc6-dbg, in
// the sandbox image) main_arena is taken from its symbol, and the scan agrees with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_main_arena_symbol_and_scan_agree() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-846-symbol", "heap846", HEAP_846_FIXTURE).await;
    let pid = at_846(&state, "plain").await;
    let truth = ptr_at(&state, pid, "arena_truth", 0).await;
    let symbol = arena_sources_agree(&state, truth).await;
    let status = tool(&state, "debug_info_status", json!({})).await;
    let libc = status["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| text(&m["path"]).contains("/libc.so"))
        .unwrap_or_else(|| panic!("libc is mapped: {status}"))
        .clone();
    if libc["debug_source"] != "build-id" {
        eprintln!("no libc6-dbg in this image: only the scan checked ({libc})");
        tool(&state, "stop", json!({})).await;
        return;
    }
    assert_eq!(symbol.map(hex), Some(hex(truth)), "{libc}");
    let bins = tool(&state, "heap_bins", json!({})).await;
    assert_eq!(bins["main_arena_from"], "symbol", "{bins}");
    assert_eq!(bins["main_arena"], hex(truth), "{bins}");
    tool(&state, "stop", json!({})).await;
}

// #916: the program's own sbrk before its first malloc. [heap] starts with that memory
// and the main arena's first chunk (the tcache) is past it, where the break was at
// malloc's first sbrk: top's end minus system_mem. The walk starts there: the chunks are
// in_use, not corrupt, and the foreign memory is a gap up to the first chunk. Odd sizes
// leave the first chunk 16-aligned past it; memory of words that read as chunk sizes
// (0x31) and a prefix larger than the arena (the scan's system_mem check) change nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_starts_past_a_foreign_sbrk_before_the_first_malloc() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-916-pre", "heap846", HEAP_846_FIXTURE).await;
    for mode in [
        "prez:1",
        "prez:0x18",
        "pre31:0x1000",
        "pre31:0x1001",
        "prez:0x100000",
        "pre31:0x100007",
    ] {
        let pid = at_846(&state, mode).await;
        let truth = ptr_at(&state, pid, "arena_truth", 0).await;
        let foreign = ptr_at(&state, pid, "foreign", 0).await;
        let len = ptr_at(&state, pid, "foreign_len", 0).await;
        let first = (foreign + len + 15) & !15;
        let before = ptr_at(&state, pid, "before", 0).await;
        let c = chunk(&state, before).await;
        assert_eq!(c["state"], "in_use", "{mode}: {c}");
        assert_eq!(c["chunk"], hex(before - 16), "{mode}: {c}");
        assert_eq!(
            c["heap"]["start"],
            hex(foreign),
            "{mode}: [heap] starts with the sbrk: {c}"
        );
        for s in ["a", "b", "c", "d", "after", "after2"] {
            let p = ptr_at(&state, pid, s, 0).await;
            let c = chunk(&state, p).await;
            assert_eq!(c["state"], "in_use", "{mode} {s}: {c}");
            assert_eq!(c["chunk"], hex(p - 16), "{mode} {s}: {c}");
        }
        let tc = chunk(&state, first + 0x20).await;
        assert_eq!(
            tc["chunk"],
            hex(first),
            "{mode}: the tcache is the first chunk: {tc}"
        );
        assert_eq!(tc["size"], "0x290", "{mode}: {tc}");
        assert!(tc["prev_chunk"].is_null(), "{mode}: {tc}");
        for p in [foreign, foreign + len / 2, first - 1] {
            let gap = chunk(&state, p).await;
            assert_eq!(gap["state"], "gap", "{mode} {}: {gap}", hex(p));
            assert_eq!(gap["gap_start"], hex(foreign), "{mode}: {gap}");
            assert_eq!(gap["gap_end"], hex(first), "{mode}: {gap}");
        }
        let bins = tool(&state, "heap_bins", json!({})).await;
        assert_eq!(bins["main_arena"], hex(truth), "{mode}: {bins}");
        assert_eq!(bins["tcache"][0]["tcache"], hex(first), "{mode}: {bins}");
        arena_sources_agree(&state, truth).await;
        tool(&state, "stop", json!({})).await;
    }
}

// #925: `system_mem` is one word of the target's. Overwritten to name a later chunk
// boundary (`c`'s) or `top` as the main arena's first chunk on a heap with nothing
// sbrk'd before malloc's, it is refused: the main thread's tcache struct (the first
// chunk) is below it. The walk starts at [heap] as without it, every chunk reads in_use,
// and the refusal is noted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forged_system_mem_puts_no_chunk_in_a_gap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-925-forge", "heap846", HEAP_846_FIXTURE).await;
    for mode in ["forgemid", "forgetop"] {
        let pid = at_846(&state, mode).await;
        let truth = ptr_at(&state, pid, "arena_truth", 0).await;
        for s in ["before", "a", "b", "c", "d"] {
            let p = ptr_at(&state, pid, s, 0).await;
            let c = chunk(&state, p).await;
            assert_eq!(c["state"], "in_use", "{mode} {s}: {c}");
            assert_eq!(c["chunk"], hex(p - 16), "{mode} {s}: {c}");
            let note = c["first_chunk_note"].as_str().unwrap_or_default();
            assert!(note.contains("system_mem"), "{mode} {s}: {c}");
        }
        let start = u64::from_str_radix(
            chunk(&state, ptr_at(&state, pid, "a", 0).await).await["heap"]["start"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
            16,
        )
        .unwrap();
        let tc = chunk(&state, start + 0x20).await;
        assert_eq!(tc["chunk"], hex(start), "{mode}: {tc}");
        assert_eq!(tc["size"], "0x290", "{mode}: {tc}");
        let bins = tool(&state, "heap_bins", json!({})).await;
        assert_eq!(bins["main_arena"], hex(truth), "{mode}: {bins}");
        assert_eq!(bins["tcache"][0]["tcache"], hex(start), "{mode}: {bins}");
        tool(&state, "stop", json!({})).await;
    }
}

// #925: a freed 0x3000-byte buffer of words of 17 has 0x11, 0x11 at the page boundary
// inside it, the shape of glibc's fenceposts. Its size is recorded by the chunk after it
// (it is on the unsorted bin), and 17 fills the words around them: it reads freed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_freed_buffer_of_17s_is_not_fenceposts() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-925-17", "heap846", HEAP_846_FIXTURE).await;
    let pid = at_846(&state, "stale17").await;
    let buf = ptr_at(&state, pid, "foreign", 0).await;
    for p in [buf, buf + 0x1800] {
        let c = chunk(&state, p).await;
        assert_eq!(c["state"], "freed", "{}: {c}", hex(p));
        assert_eq!(c["chunk"], hex(buf - 16), "{c}");
        assert_eq!(c["bin"], "unsorted", "{c}");
    }
    tool(&state, "stop", json!({})).await;
}

// #916: the free old top before glibc's fenceposts gets a larger size: 0x4141, or one
// running over the fenceposts and the foreign memory exactly to the next run's first
// chunk (whose header is valid). It was one free chunk swallowing them; its size does
// not fit the heap around it (fenceposts inside, no header or no prev_size of it at its
// end), so it, the fenceposts and the foreign memory are corrupt, with the old top named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_chunk_reports_an_enlarged_old_top_as_corrupt() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-916-oldtop", "heap846", HEAP_846_FIXTURE).await;
    for mode in ["oldtop", "oldtopbig"] {
        let pid = at_846(&state, mode).await;
        let oldtop = ptr_at(&state, pid, "oldtop", 0).await;
        let old_brk = ptr_at(&state, pid, "old_brk", 0).await;
        let foreign = ptr_at(&state, pid, "foreign", 0).await;
        let after = ptr_at(&state, pid, "after", 0).await;
        let size = word(pid, oldtop + 8) & !7;
        if mode == "oldtopbig" {
            assert_eq!(oldtop + size, after - 16, "{mode}");
        }
        for p in [
            oldtop + 0x10,
            old_brk - 0x18,
            old_brk - 0x8,
            foreign + 0x100,
        ] {
            if p >= oldtop + size {
                continue;
            }
            let c = chunk(&state, p).await;
            assert_eq!(c["state"], "corrupt", "{mode} {}: {c}", hex(p));
            assert_eq!(c["corrupt_at"], hex(oldtop), "{mode} {}: {c}", hex(p));
            assert_eq!(c["size_field"], hex(word(pid, oldtop + 8)), "{mode}: {c}");
        }
        let before = chunk(&state, ptr_at(&state, pid, "before", 0).await).await;
        assert_eq!(before["state"], "in_use", "{mode}: {before}");
        tool(&state, "stop", json!({})).await;
    }
}

/// #939: `M_ARENA_MAX=1`. `main` records `[heap]`'s start (`heap0`) and mallocs as the
/// #846 fixture's `truth()`, then `before` and `a` .. `d`, starts a worker and calls
/// `pthread_exit`. The worker mallocs `w` first (its tcache struct lands past `d`) and
/// waits until the leader is a zombie. The leader's tcache struct, the first chunk, stays
/// allocated: glibc frees a struct only when a thread it started ends. By mode, `exit`:
/// nothing more; `forge`: the main arena's `system_mem` is overwritten to name `c`'s
/// chunk as the first chunk (#925); `frees`: before `pthread_exit` the leader frees `e`
/// (tcache[0x50]) and `f` (tcache[0x90]) and frees `d` twice (tcache[0x30], its key
/// cleared in between: a cycle), after a thread that ends with `pthread_exit` first, so
/// the leader's own `pthread_exit` loads nothing (libgcc_s) that would malloc them back.
/// `fpsbrk` (no threads): the program `sbrk`s a zeroed page with a 0x291 header at its
/// start before its first malloc, then `before` and `a`, and `checkpoint`.
const HEAP_939_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <fcntl.h>
#include <malloc.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

unsigned long arena_truth;
void *heap0, *before, *a, *b, *c, *d, *e, *f, *w;
const char *mode;
pthread_barrier_t ready;

__attribute__((noinline)) void checkpoint(void) { __asm__ volatile(""); }

static void truth(void) {
    void *p = malloc(0x4f8);
    void *g = malloc(0x18);
    free(p);
    arena_truth = *(unsigned long *)p - 96;
    p = malloc(0x4f8);
    (void)g;
}

/* No stdio: it would malloc. */
static int leader_ended(void) {
    char path[64], buf[512];
    snprintf(path, sizeof path, "/proc/self/task/%d/stat", (int)getpid());
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 1;
    ssize_t n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return 1;
    buf[n] = 0;
    char *r = strrchr(buf, ')');
    return r && (r[2] == 'Z' || r[2] == 'X');
}

static void *quit(void *x) {
    pthread_exit(x);
}

static void *worker(void *x) {
    w = malloc(0x48);
    pthread_barrier_wait(&ready);
    while (!leader_ended()) usleep(1000);
    if (!strcmp(mode, "forge")) {
        unsigned long top = ((unsigned long *)arena_truth)[12];
        unsigned long end = top + (((unsigned long *)top)[1] & ~7ul);
        *(unsigned long *)(arena_truth + 2184) = end - ((unsigned long)c - 16);
    }
    checkpoint();
    _exit(0);
    return x;
}

int main(int argc, char **argv) {
    mode = argc > 1 ? argv[1] : "exit";
    if (!strcmp(mode, "fpsbrk")) {
        char *p = sbrk(0x1000);
        heap0 = p;
        memset(p, 0, 0x1000);
        ((unsigned long *)(((unsigned long)p + 15) & ~15ul))[1] = 0x291;
        before = malloc(0x100);
        a = malloc(0x28);
        checkpoint();
        return 0;
    }
    mallopt(M_ARENA_MAX, 1);
    heap0 = sbrk(0);
    truth();
    before = malloc(0x100);
    a = malloc(0x28); b = malloc(0x28); c = malloc(0x28); d = malloc(0x28);
    e = malloc(0x48); f = malloc(0x88);
    pthread_t t;
    if (!strcmp(mode, "frees")) {
        pthread_create(&t, 0, quit, 0);
        pthread_join(t, 0);
    }
    pthread_barrier_init(&ready, 0, 2);
    pthread_create(&t, 0, worker, 0);
    pthread_barrier_wait(&ready);
    if (!strcmp(mode, "frees")) {
        free(e);
        free(f);
        free(d);
        ((unsigned long *)d)[1] = 0; /* the tcache key: glibc would see the double free */
        free(d);
    }
    pthread_exit(0);
}
"#;

/// Launch the #939 fixture in `mode` and continue to `checkpoint`, hit in the worker
/// with the leader a zombie: (pid, the worker's tid).
async fn at_939(state: &Arc<Mutex<AppState>>, mode: &str) -> (i64, i64) {
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "heap939", "args": [mode], "breakpoints": "none" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = cont(state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{mode}: {stop}");
    let tid = reason["tid"].as_i64().expect("tid");
    if mode == "fpsbrk" {
        assert_eq!(tid, pid, "{mode}: {stop}");
        return (pid, tid);
    }
    assert_ne!(tid, pid, "{mode}: hit in the worker: {stop}");
    let stat = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/stat")).unwrap();
    let st = stat.rsplit_once(')').unwrap().1.trim_start().chars().next();
    assert_eq!(st, Some('Z'), "{mode}: the leader is a zombie");
    (pid, tid)
}

/// `reset` kills the worker and collects the leader. `stop` would leave the worker
/// stopped and the leader a zombie child of the test process, which the surface tests'
/// zombie check counts (#939).
async fn reset_939(state: &Arc<Mutex<AppState>>, pid: i64) {
    let reset = tool(state, "reset", json!({})).await;
    assert_eq!(reset["killed"], json!([pid]), "{reset}");
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "the leader is reaped, not left a zombie"
    );
}

/// The start of `[heap]` from the fixture's `heap0`, aligned as glibc's first chunk.
async fn heap_start_939(state: &Arc<Mutex<AppState>>, tid: i64) -> u64 {
    (ptr_at(state, tid, "heap0", 0).await + 15) & !15
}

// #939: the leader called `pthread_exit` while the worker runs (a zombie, its
// `/proc/<pid>/root` and memory gone). heap_chunk and heap_bins read libc and the heap
// through a live task: every chunk reads in_use where it is, the leader's tcache struct
// (the first chunk) too, and both tcaches are listed: the leader's (ended) at [heap]'s
// start, glibc never frees it, and the worker's own, past `d`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heap_tools_read_after_the_leader_ends() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-939", "heap939", HEAP_939_FIXTURE).await;
    let (pid, tid) = at_939(&state, "exit").await;
    let truth = ptr_at(&state, tid, "arena_truth", 0).await;
    let start = heap_start_939(&state, tid).await;
    for s in ["before", "a", "b", "c", "d", "w"] {
        let p = ptr_at(&state, tid, s, 0).await;
        let c = chunk(&state, p).await;
        assert_eq!(c["state"], "in_use", "{s}: {c}");
        assert_eq!(c["chunk"], hex(p - 16), "{s}: {c}");
        assert!(c.get("first_chunk_note").is_none(), "{s}: {c}");
    }
    let first = chunk(&state, start + 0x20).await;
    assert_eq!(first["chunk"], hex(start), "{first}");
    assert_eq!(first["size"], "0x290", "{first}");
    assert_eq!(first["state"], "in_use", "{first}");
    let bins = tool(&state, "heap_bins", json!({})).await;
    assert_eq!(bins["main_arena"], hex(truth), "{bins}");
    let w = ptr_at(&state, tid, "w", 0).await;
    let tcaches = bins["tcache"]
        .as_array()
        .unwrap_or_else(|| panic!("{bins}"));
    assert_eq!(tcaches.len(), 2, "the leader's and the worker's: {bins}");
    assert_eq!(tcaches[0]["tid"], pid, "{bins}");
    assert_eq!(tcaches[0]["tcache"], hex(start), "{bins}");
    assert_eq!(tcaches[0]["ended"], true, "{bins}");
    assert_eq!(tcaches[1]["tid"], tid, "{bins}");
    assert!(tcaches[1].get("ended").is_none(), "{bins}");
    let tc = u64::from_str_radix(
        tcaches[1]["tcache"]
            .as_str()
            .unwrap_or_else(|| panic!("{bins}"))
            .trim_start_matches("0x"),
        16,
    )
    .unwrap();
    assert!(start < tc && tc < w, "the worker's own struct: {bins}");
    reset_939(&state, pid).await;
}

// #939 / #925: after the leader ends no live thread names its tcache struct at [heap]'s
// start, and the worker's struct is past `c`. `system_mem` is overwritten to name `c`'s
// chunk as the first. The chunk at [heap]'s start still reads as a tcache struct, so the
// name is refused: `before`, `a` and `b` read in_use, not hidden in a gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forged_system_mem_is_refused_after_the_leader_ends() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-939-forge", "heap939", HEAP_939_FIXTURE).await;
    let (pid, tid) = at_939(&state, "forge").await;
    let start = heap_start_939(&state, tid).await;
    for s in ["before", "a", "b", "c", "d", "w"] {
        let p = ptr_at(&state, tid, s, 0).await;
        let c = chunk(&state, p).await;
        assert_eq!(c["state"], "in_use", "{s}: {c}");
        assert_eq!(c["chunk"], hex(p - 16), "{s}: {c}");
        let note = c["first_chunk_note"].as_str().unwrap_or_default();
        assert!(note.contains("reads as a tcache struct"), "{s}: {c}");
    }
    let first = chunk(&state, start + 0x20).await;
    assert_eq!(first["chunk"], hex(start), "{first}");
    assert_eq!(first["state"], "in_use", "{first}");
    reset_939(&state, pid).await;
}

// #939: chunks the leader freed before `pthread_exit` stay on its tcache, which glibc
// never frees: after it ends they read freed in the leader's bins, the double free a
// cycle, and heap_bins lists them under the leader (ended), not as in_use or nowhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunks_the_leader_freed_stay_on_its_tcache_after_it_ends() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-939-frees", "heap939", HEAP_939_FIXTURE).await;
    let (pid, tid) = at_939(&state, "frees").await;
    let start = heap_start_939(&state, tid).await;
    for (s, b) in [
        ("e", "tcache[0x50]"),
        ("f", "tcache[0x90]"),
        ("d", "tcache[0x30]"),
    ] {
        let p = ptr_at(&state, tid, s, 0).await;
        let c = chunk(&state, p).await;
        assert_eq!(c["state"], "freed", "{s}: {c}");
        assert_eq!(c["bin"], b, "{s}: {c}");
        assert_eq!(c["thread"].as_i64(), Some(pid), "{s}: {c}");
        assert_eq!(c["chunk"], hex(p - 16), "{s}: {c}");
        let double = text(&c["note"]).contains("double free");
        assert_eq!(double, s == "d", "{s}: {c}");
    }
    for s in ["before", "a", "b", "c", "w"] {
        let p = ptr_at(&state, tid, s, 0).await;
        assert_eq!(chunk(&state, p).await["state"], "in_use", "{s}");
    }
    let d = ptr_at(&state, tid, "d", 0).await;
    let bins = tool(&state, "heap_bins", json!({})).await;
    let tcaches = bins["tcache"]
        .as_array()
        .unwrap_or_else(|| panic!("{bins}"));
    let leader = tcaches
        .iter()
        .find(|t| t["tid"] == pid)
        .unwrap_or_else(|| panic!("the leader's tcache: {bins}"));
    assert_eq!(leader["tcache"], hex(start), "{bins}");
    assert_eq!(leader["ended"], true, "{bins}");
    let leader_bins = &leader["bins"];
    let tc30 = bin(leader_bins, "tcache[0x30]");
    assert_eq!(tc30["count"], 2, "{tc30}");
    assert_eq!(tc30["cycle"], true, "{tc30}");
    assert_eq!(tc30["chunks"][0], hex(d - 16), "{tc30}");
    for (s, b) in [("e", "tcache[0x50]"), ("f", "tcache[0x90]")] {
        let p = ptr_at(&state, tid, s, 0).await;
        let l = bin(leader_bins, b);
        assert_eq!(l["count"], 1, "{l}");
        assert_eq!(l["chunks"], json!([hex(p - 16)]), "{l}");
    }
    // The leader's tid still selects its tcache.
    let only = tool(&state, "heap_bins", json!({ "thread": pid })).await;
    assert_eq!(only["tcache"].as_array().map(Vec::len), Some(1), "{only}");
    assert_eq!(only["tcache"][0]["tid"], pid, "{only}");
    reset_939(&state, pid).await;
}

// #939: a program that sbrk'd memory before its first malloc and left a 0x290 size with
// null entries at [heap]'s start: a tcache struct to look at, but the live leader's TLS
// names its struct where system_mem puts the first chunk, so that name is taken and the
// lookalike reads gap, not a reason to walk from [heap]'s start into corrupt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tcache_lookalike_sbrkd_before_malloc_is_not_the_first_chunk() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-heap-939-fp", "heap939", HEAP_939_FIXTURE).await;
    let (pid, _) = at_939(&state, "fpsbrk").await;
    let start = heap_start_939(&state, pid).await;
    for s in ["before", "a"] {
        let p = ptr_at(&state, pid, s, 0).await;
        let c = chunk(&state, p).await;
        assert_eq!(c["state"], "in_use", "{s}: {c}");
        assert_eq!(c["chunk"], hex(p - 16), "{s}: {c}");
        assert!(c.get("first_chunk_note").is_none(), "{s}: {c}");
    }
    let lookalike = chunk(&state, start + 0x20).await;
    assert_eq!(lookalike["state"], "gap", "{lookalike}");
    tool(&state, "stop", json!({})).await;
}
