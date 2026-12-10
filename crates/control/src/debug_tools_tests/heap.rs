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
